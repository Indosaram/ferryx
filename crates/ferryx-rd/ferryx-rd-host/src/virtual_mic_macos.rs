//! The macOS virtual microphone: the FerryxMic HAL plug-in
//! (`drivers/macos/FerryxMic`) mirrors whatever is played into its hidden
//! writer device (`dev.ferryx.mic.writer`) as the input device "Ferryx
//! Microphone" (`dev.ferryx.mic`). This sink plays the host mix into the writer
//! through a CoreAudio IOProc fed from a lock-free ring.

use std::ffi::c_void;
use std::mem::size_of;
use std::ptr;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{
    atomic::{AtomicBool, AtomicUsize, Ordering},
    Arc, Mutex, PoisonError,
};
use std::time::Duration;

use core_foundation::base::{CFType, CFTypeRef, TCFType};
use core_foundation::number::CFNumber;
use core_foundation::string::{CFString, CFStringRef};
use ferryx_rd_proto::MicSinkState;
use objc2_core_audio_types::{AudioBuffer, AudioBufferList};
use rtrb::{Consumer, Producer, RingBuffer};
use tracing::warn;

use crate::virtual_mic::{
    queue_wait, write_block, SinkFeed, UnderrunLog, VirtualMicSink, MIC_BLOCK_SAMPLES,
    RING_SAMPLES,
};
use crate::virtual_mic_default::{AudioChange, AudioInputs};

pub use crate::virtual_mic_default::MIC_UID;
pub const WRITER_UID: &str = "dev.ferryx.mic.writer";
/// The plug-in contract version this host was built against
/// (`FerryxMicConfig.hpp` `DriverVersion`); an older plug-in needs an update.
pub const DRIVER_VERSION: u32 = 1;
/// The plug-in's IO buffer (`FerryxMicConfig.hpp` `IOBufferFrames`); the HAL
/// leaves the buffer size to the client, so the writer asks for it.
const IO_BUFFER_FRAMES: u32 = 240;

type AudioObjectId = u32;
type OsStatus = i32;
type IoProc = unsafe extern "C" fn(
    AudioObjectId,
    *const c_void,
    *const AudioBufferList,
    *const c_void,
    *mut AudioBufferList,
    *const c_void,
    *mut c_void,
) -> OsStatus;

#[repr(C)]
struct PropertyAddress {
    selector: u32,
    scope: u32,
    element: u32,
}

const fn fourcc(code: &[u8; 4]) -> u32 {
    u32::from_be_bytes(*code)
}

const SYSTEM_OBJECT: AudioObjectId = 1;
const SCOPE_GLOBAL: u32 = fourcc(b"glob");
const ELEMENT_MAIN: u32 = 0;
const TRANSLATE_UID_TO_DEVICE: u32 = fourcc(b"uidd");
const BUFFER_FRAME_SIZE: u32 = fourcc(b"fsiz");
const DEVICE_IS_ALIVE: u32 = fourcc(b"livn");
/// `'fxvr'`: a CFNumber holding the plug-in's `DriverVersion`.
const VERSION_PROPERTY: u32 = fourcc(b"fxvr");
const DEVICES: u32 = fourcc(b"dev#");
const DEFAULT_INPUT_DEVICE: u32 = fourcc(b"dIn ");
const SERVICE_RESTARTED: u32 = fourcc(b"srst");
const DEVICE_UID: u32 = fourcc(b"uid ");

type PropertyListener =
    unsafe extern "C" fn(AudioObjectId, u32, *const PropertyAddress, *mut c_void) -> OsStatus;

#[link(name = "CoreAudio", kind = "framework")]
extern "C" {
    fn AudioObjectGetPropertyData(
        object: AudioObjectId,
        address: *const PropertyAddress,
        qualifier_size: u32,
        qualifier: *const c_void,
        data_size: *mut u32,
        data: *mut c_void,
    ) -> OsStatus;
    fn AudioObjectSetPropertyData(
        object: AudioObjectId,
        address: *const PropertyAddress,
        qualifier_size: u32,
        qualifier: *const c_void,
        data_size: u32,
        data: *const c_void,
    ) -> OsStatus;
    fn AudioDeviceCreateIOProcID(
        device: AudioObjectId,
        io_proc: IoProc,
        client_data: *mut c_void,
        proc_id: *mut Option<IoProc>,
    ) -> OsStatus;
    fn AudioDeviceDestroyIOProcID(device: AudioObjectId, proc_id: IoProc) -> OsStatus;
    fn AudioDeviceStart(device: AudioObjectId, proc_id: Option<IoProc>) -> OsStatus;
    fn AudioDeviceStop(device: AudioObjectId, proc_id: Option<IoProc>) -> OsStatus;
    fn AudioObjectAddPropertyListener(
        object: AudioObjectId,
        address: *const PropertyAddress,
        listener: PropertyListener,
        client_data: *mut c_void,
    ) -> OsStatus;
    fn AudioObjectRemovePropertyListener(
        object: AudioObjectId,
        address: *const PropertyAddress,
        listener: PropertyListener,
        client_data: *mut c_void,
    ) -> OsStatus;
}

fn global(selector: u32) -> PropertyAddress {
    PropertyAddress {
        selector,
        scope: SCOPE_GLOBAL,
        element: ELEMENT_MAIN,
    }
}

/// The HAL device with this UID; hidden devices resolve too.
fn device_for_uid(uid: &str) -> Option<AudioObjectId> {
    let uid = CFString::new(uid);
    let uid_ref: CFStringRef = uid.as_concrete_TypeRef();
    let mut device: AudioObjectId = 0;
    let mut size = size_of::<AudioObjectId>() as u32;
    // SAFETY: the qualifier is one CFStringRef kept alive by `uid`, and the
    // output is a live AudioObjectID of the size passed.
    let status = unsafe {
        AudioObjectGetPropertyData(
            SYSTEM_OBJECT,
            &global(TRANSLATE_UID_TO_DEVICE),
            size_of::<CFStringRef>() as u32,
            ptr::from_ref(&uid_ref).cast(),
            &mut size,
            ptr::from_mut(&mut device).cast(),
        )
    };
    (status == 0 && device != 0).then_some(device)
}

fn driver_version(device: AudioObjectId) -> Option<u32> {
    let mut value: CFTypeRef = ptr::null();
    let mut size = size_of::<CFTypeRef>() as u32;
    // SAFETY: the output is one CFPropertyListRef slot of the size passed.
    let status = unsafe {
        AudioObjectGetPropertyData(
            device,
            &global(VERSION_PROPERTY),
            0,
            ptr::null(),
            &mut size,
            ptr::from_mut(&mut value).cast(),
        )
    };
    if status != 0 || value.is_null() {
        return None;
    }
    // SAFETY: the HAL hands out property-list values retained for the caller.
    let value = unsafe { CFType::wrap_under_create_rule(value) };
    value
        .downcast::<CFNumber>()?
        .to_i32()
        .and_then(|version| u32::try_from(version).ok())
}

fn is_alive(device: AudioObjectId) -> bool {
    let mut alive: u32 = 0;
    let mut size = size_of::<u32>() as u32;
    // SAFETY: the output is a live u32 of the size passed.
    let status = unsafe {
        AudioObjectGetPropertyData(
            device,
            &global(DEVICE_IS_ALIVE),
            0,
            ptr::null(),
            &mut size,
            ptr::from_mut(&mut alive).cast(),
        )
    };
    status == 0 && alive != 0
}

fn installed_state(device: AudioObjectId) -> MicSinkState {
    match driver_version(device) {
        Some(version) if version >= DRIVER_VERSION => MicSinkState::Ready,
        _ => MicSinkState::NeedsUpdate,
    }
}

/// Whether the plug-in is installed and current. Creates nothing.
pub fn probe() -> MicSinkState {
    device_for_uid(WRITER_UID).map_or(MicSinkState::NotInstalled, installed_state)
}

/// The installed plug-in's contract version (`'fxvr'`), if one is loaded.
pub fn installed_version() -> Option<u32> {
    device_for_uid(WRITER_UID).and_then(driver_version)
}

const INPUT_NOTIFICATIONS: [u32; 3] = [DEVICES, DEFAULT_INPUT_DEVICE, SERVICE_RESTARTED];

/// Where the HAL's notification thread delivers. A static, not the listener's client data: a
/// notification already in flight when the listener is removed must have nothing to dangle.
/// The client data only numbers the subscription, so one abandoned to a hung audio service
/// cannot deliver to, or remove the listeners of, a later one.
static INPUT_CHANGES: Mutex<Option<(usize, Sender<AudioChange>)>> = Mutex::new(None);
static SUBSCRIPTIONS: AtomicUsize = AtomicUsize::new(0);

unsafe extern "C" fn input_changed(
    _object: AudioObjectId,
    count: u32,
    addresses: *const PropertyAddress,
    client_data: *mut c_void,
) -> OsStatus {
    // SAFETY: the HAL passes `count` addresses, valid for this call.
    let addresses = unsafe { std::slice::from_raw_parts(addresses, count as usize) };
    let current = INPUT_CHANGES.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some((_, changes)) = current
        .as_ref()
        .filter(|(id, _)| *id == client_data as usize)
    {
        for address in addresses {
            let change = if address.selector == SERVICE_RESTARTED {
                AudioChange::ServiceRestarted
            } else {
                AudioChange::Devices
            };
            // The receiver outlives the listeners, so this cannot fail while they are installed.
            let _ = changes.send(change);
        }
    }
    0
}

/// The HAL's inputs and their notifications, for one driver install at a time.
pub struct HalInputs {
    id: usize,
    changes: Receiver<AudioChange>,
}

impl HalInputs {
    /// Starts listening; subscribe before whatever restarts the audio service.
    pub fn subscribe() -> Result<Self, OsStatus> {
        let (sender, receiver) = mpsc::channel();
        let id = SUBSCRIPTIONS.fetch_add(1, Ordering::Relaxed) + 1;
        *INPUT_CHANGES.lock().unwrap_or_else(PoisonError::into_inner) = Some((id, sender));
        // Dropping removes whatever was added if a later listener fails.
        let inputs = Self {
            id,
            changes: receiver,
        };
        for selector in INPUT_NOTIFICATIONS {
            // SAFETY: the address is read during the call, and the listener is a plain
            // function that never dereferences its client data.
            let status = unsafe {
                AudioObjectAddPropertyListener(
                    SYSTEM_OBJECT,
                    &global(selector),
                    input_changed,
                    id as *mut c_void,
                )
            };
            if status != 0 {
                return Err(status);
            }
        }
        Ok(inputs)
    }
}

impl Drop for HalInputs {
    fn drop(&mut self) {
        for selector in INPUT_NOTIFICATIONS {
            // SAFETY: the same object, address, listener and client data as the add.
            unsafe {
                AudioObjectRemovePropertyListener(
                    SYSTEM_OBJECT,
                    &global(selector),
                    input_changed,
                    self.id as *mut c_void,
                );
            }
        }
        INPUT_CHANGES
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take_if(|(id, _)| *id == self.id);
    }
}

fn device_uid(device: AudioObjectId) -> Option<String> {
    let mut uid: CFStringRef = ptr::null();
    let mut size = size_of::<CFStringRef>() as u32;
    // SAFETY: the output is one CFStringRef slot of the size passed.
    let status = unsafe {
        AudioObjectGetPropertyData(
            device,
            &global(DEVICE_UID),
            0,
            ptr::null(),
            &mut size,
            ptr::from_mut(&mut uid).cast(),
        )
    };
    if status != 0 || uid.is_null() {
        return None;
    }
    // SAFETY: the HAL hands out the UID retained for the caller.
    Some(unsafe { CFString::wrap_under_create_rule(uid) }.to_string())
}

impl AudioInputs for HalInputs {
    fn default_input(&self) -> Option<String> {
        let mut device: AudioObjectId = 0;
        let mut size = size_of::<AudioObjectId>() as u32;
        // SAFETY: the output is a live AudioObjectID of the size passed.
        let status = unsafe {
            AudioObjectGetPropertyData(
                SYSTEM_OBJECT,
                &global(DEFAULT_INPUT_DEVICE),
                0,
                ptr::null(),
                &mut size,
                ptr::from_mut(&mut device).cast(),
            )
        };
        (status == 0 && device != 0)
            .then(|| device_uid(device))
            .flatten()
    }

    fn has_device(&self, uid: &str) -> bool {
        device_for_uid(uid).is_some()
    }

    fn set_default_input(&self, uid: &str) -> bool {
        let Some(device) = device_for_uid(uid) else {
            return false;
        };
        // SAFETY: the input is one AudioObjectID of the size passed.
        let status = unsafe {
            AudioObjectSetPropertyData(
                SYSTEM_OBJECT,
                &global(DEFAULT_INPUT_DEVICE),
                0,
                ptr::null(),
                size_of::<AudioObjectId>() as u32,
                ptr::from_ref(&device).cast(),
            )
        };
        status == 0
    }

    fn next_change(&self, quiet: Duration) -> Option<AudioChange> {
        self.changes.recv_timeout(quiet).ok()
    }
}

/// A started IOProc on the writer device.
struct Running {
    device: AudioObjectId,
    proc_id: IoProc,
    /// Owned here, used only by the IOProc between start and stop.
    consumer: *mut (Consumer<f32>, SinkFeed),
}

// SAFETY: `consumer` is touched only by the HAL's IO thread while the IOProc
// runs; `Drop` stops and destroys the IOProc before freeing it.
unsafe impl Send for Running {}

impl Drop for Running {
    fn drop(&mut self) {
        // SAFETY: `proc_id` was created on `device` and is stopped and
        // destroyed once; after that no IO cycle reads `consumer`.
        unsafe {
            AudioDeviceStop(self.device, Some(self.proc_id));
            AudioDeviceDestroyIOProcID(self.device, self.proc_id);
            drop(Box::from_raw(self.consumer));
        }
    }
}

pub struct HalMicSink {
    producer: Option<Producer<f32>>,
    running: Option<Running>,
    state: MicSinkState,
    underruns: UnderrunLog,
    overflowed: Arc<AtomicBool>,
    cycle: Arc<AtomicUsize>,
}

impl HalMicSink {
    /// Starts playing into the writer device. A missing or outdated plug-in
    /// yields `NotInstalled` / `NeedsUpdate`; a HAL error yields `Failed`.
    pub fn open() -> Self {
        let Some(device) = device_for_uid(WRITER_UID) else {
            return Self::failed(MicSinkState::NotInstalled);
        };
        let state = installed_state(device);
        if state != MicSinkState::Ready {
            return Self::failed(state);
        }
        let frames = IO_BUFFER_FRAMES;
        // SAFETY: the input is a live u32 of the size passed.
        let status = unsafe {
            AudioObjectSetPropertyData(
                device,
                &global(BUFFER_FRAME_SIZE),
                0,
                ptr::null(),
                size_of::<u32>() as u32,
                ptr::from_ref(&frames).cast(),
            )
        };
        if status != 0 {
            warn!(status, "FerryxMic writer kept its default IO buffer size");
        }
        let (producer, consumer) = RingBuffer::new(RING_SAMPLES);
        let feed = SinkFeed::default();
        let underruns = feed.underruns();
        let overflowed = feed.overflowed();
        let cycle = feed.cycle();
        let consumer = Box::into_raw(Box::new((consumer, feed)));
        let mut proc_id = None;
        // SAFETY: `consumer` stays valid until `Running` (or the failure path
        // below) frees it, after the IOProc is gone.
        let status = unsafe {
            AudioDeviceCreateIOProcID(device, play_into_writer, consumer.cast(), &mut proc_id)
        };
        let Some(proc_id) = proc_id.filter(|_| status == 0) else {
            warn!(status, "creating the FerryxMic writer IOProc failed");
            // SAFETY: no IOProc was created, so nothing else holds `consumer`.
            drop(unsafe { Box::from_raw(consumer) });
            return Self::failed(MicSinkState::Failed);
        };
        let running = Running {
            device,
            proc_id,
            consumer,
        };
        // SAFETY: the IOProc was created on this device just above.
        let status = unsafe { AudioDeviceStart(device, Some(proc_id)) };
        if status != 0 {
            warn!(status, "starting the FerryxMic writer failed");
            return Self::failed(MicSinkState::Failed);
        }
        Self {
            producer: Some(producer),
            running: Some(running),
            state: MicSinkState::Ready,
            underruns: UnderrunLog::new(underruns),
            overflowed,
            cycle,
        }
    }

    fn failed(state: MicSinkState) -> Self {
        Self {
            producer: None,
            running: None,
            state,
            underruns: UnderrunLog::default(),
            overflowed: Arc::default(),
            cycle: Arc::default(),
        }
    }
}

impl Drop for HalMicSink {
    fn drop(&mut self) {
        self.underruns.report();
    }
}

impl VirtualMicSink for HalMicSink {
    fn write_10ms(&mut self, pcm: &[f32; MIC_BLOCK_SAMPLES]) {
        let Some(producer) = self.producer.as_mut() else {
            return;
        };
        write_block(producer, pcm, &self.overflowed);
        self.underruns.tick();
    }

    fn state(&self) -> MicSinkState {
        match &self.running {
            // The plug-in was removed under a running writer.
            Some(running) if !is_alive(running.device) => MicSinkState::Failed,
            _ => self.state,
        }
    }

    fn queued(&self) -> std::time::Duration {
        self.producer
            .as_ref()
            .map_or(std::time::Duration::ZERO, |producer| {
                queue_wait(
                    RING_SAMPLES - producer.slots(),
                    self.cycle.load(Ordering::Relaxed),
                )
            })
    }
}

/// The writer's IOProc: fills the (mono) output from the ring, a faded gap on
/// underrun. Runs on the HAL's real-time thread: no locks, no allocation.
unsafe extern "C" fn play_into_writer(
    _device: AudioObjectId,
    _now: *const c_void,
    _input: *const AudioBufferList,
    _input_time: *const c_void,
    output: *mut AudioBufferList,
    _output_time: *const c_void,
    client: *mut c_void,
) -> OsStatus {
    if output.is_null() || client.is_null() {
        return 0;
    }
    // SAFETY: `client` is the consumer `HalMicSink::open` registered, alive
    // until the IOProc is destroyed, and only this thread uses it.
    let (consumer, feed) = unsafe { &mut *client.cast::<(Consumer<f32>, SinkFeed)>() };
    // SAFETY: the HAL passes a valid buffer list for this cycle; `mBuffers`
    // is a trailing array of `mNumberBuffers` entries.
    unsafe {
        let count = (*output).mNumberBuffers as usize;
        let buffers = ptr::addr_of_mut!((*output).mBuffers).cast::<AudioBuffer>();
        for index in 0..count {
            let buffer = &mut *buffers.add(index);
            if buffer.mData.is_null() {
                continue;
            }
            let samples = std::slice::from_raw_parts_mut(
                buffer.mData.cast::<f32>(),
                buffer.mDataByteSize as usize / size_of::<f32>(),
            );
            if index == 0 {
                let frames = samples.len();
                let mut out = samples.iter_mut();
                feed.fill(consumer, frames, |value| {
                    if let Some(sample) = out.next() {
                        *sample = value;
                    }
                });
            } else {
                samples.fill(0.0);
            }
        }
    }
    0
}

#[cfg(test)]
mod tests {
    //! Run on a macOS host with the FerryxMic plug-in installed:
    //! `cargo test -p ferryx-rd-host --lib -- --ignored virtual_mic_macos`.
    //! The bleed test also needs Screen Recording permission.

    use super::*;
    use crate::capture_macos::{CaptureConfig, CaptureEvent, ScreenCapture};
    use std::f32::consts::TAU;
    use std::io::{Read, Write};
    use std::process::{Command, Stdio};
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    const CHUNK_TIMEOUT: Duration = Duration::from_secs(2);
    const TONE_HZ: f32 = 1_000.0;
    /// -6 dBFS.
    const TONE_AMPLITUDE: f32 = 0.5;
    const CHILD_ENV: &str = "FERRYX_MIC_TONE_CHILD";
    const QUIET_TIMEOUT: Duration = Duration::from_secs(5);

    /// Records "Ferryx Microphone": every IO cycle's samples arrive on `chunks`.
    struct Recorder {
        device: AudioObjectId,
        proc_id: IoProc,
        sender: *mut mpsc::Sender<Vec<f32>>,
        chunks: mpsc::Receiver<Vec<f32>>,
    }

    unsafe extern "C" fn record(
        _device: AudioObjectId,
        _now: *const c_void,
        input: *const AudioBufferList,
        _input_time: *const c_void,
        _output: *mut AudioBufferList,
        _output_time: *const c_void,
        client: *mut c_void,
    ) -> OsStatus {
        if input.is_null() || (*input).mNumberBuffers == 0 {
            return 0;
        }
        let buffer = (*input).mBuffers[0];
        if buffer.mData.is_null() {
            return 0;
        }
        let samples = std::slice::from_raw_parts(
            buffer.mData.cast::<f32>(),
            buffer.mDataByteSize as usize / size_of::<f32>(),
        );
        let _ = (*client.cast::<mpsc::Sender<Vec<f32>>>()).send(samples.to_vec());
        0
    }

    impl Recorder {
        fn start() -> Self {
            let device = device_for_uid(MIC_UID).expect("Ferryx Microphone is installed");
            let (sender, chunks) = mpsc::channel();
            let sender = Box::into_raw(Box::new(sender));
            let mut proc_id = None;
            let status =
                unsafe { AudioDeviceCreateIOProcID(device, record, sender.cast(), &mut proc_id) };
            assert_eq!(status, 0, "recorder IOProc");
            let proc_id = proc_id.unwrap();
            assert_eq!(unsafe { AudioDeviceStart(device, Some(proc_id)) }, 0);
            Self {
                device,
                proc_id,
                sender,
                chunks,
            }
        }

        fn next_chunk(&self) -> Vec<f32> {
            self.chunks
                .recv_timeout(CHUNK_TIMEOUT)
                .expect("Ferryx Microphone stopped delivering audio")
        }
    }

    impl Drop for Recorder {
        fn drop(&mut self) {
            unsafe {
                AudioDeviceStop(self.device, Some(self.proc_id));
                AudioDeviceDestroyIOProcID(self.device, self.proc_id);
                drop(Box::from_raw(self.sender));
            }
        }
    }

    struct Tone(usize);

    impl Tone {
        fn block(&mut self) -> [f32; MIC_BLOCK_SAMPLES] {
            let mut block = [0.0; MIC_BLOCK_SAMPLES];
            for sample in &mut block {
                *sample = TONE_AMPLITUDE * (TAU * TONE_HZ * self.0 as f32 / 48_000.0).sin();
                self.0 += 1;
            }
            block
        }
    }

    fn sine_dbfs(samples: &[f32]) -> f32 {
        if samples.is_empty() {
            return f32::NEG_INFINITY;
        }
        let mean_square = samples.iter().map(|s| s * s).sum::<f32>() / samples.len() as f32;
        // Sine-referenced: a full-scale sine reads 0 dBFS.
        10.0 * (2.0 * mean_square).log10()
    }

    fn sck_samples(event: CaptureEvent) -> Vec<f32> {
        match event {
            CaptureEvent::Audio { pcm_f32_le, .. } => pcm_f32_le
                .chunks_exact(4)
                .map(|bytes| f32::from_le_bytes(bytes.try_into().unwrap()))
                .collect(),
            _ => Vec::new(),
        }
    }

    /// Keeps the sink's ring full, paced by the recorder's IO cycles, until
    /// `seconds` of "Ferryx Microphone" were recorded.
    fn record_while(recorder: &Recorder, seconds: f32, mut each_cycle: impl FnMut()) -> Vec<f32> {
        let mut recorded = Vec::new();
        while (recorded.len() as f32) < seconds * 48_000.0 {
            each_cycle();
            recorded.extend(recorder.next_chunk());
        }
        recorded
    }

    #[test]
    #[ignore = "needs the FerryxMic plug-in installed"]
    fn mic_writer_sink_feeds_the_ferryx_microphone() {
        assert_eq!(probe(), MicSinkState::Ready);
        let mut sink = HalMicSink::open();
        assert_eq!(sink.state(), MicSinkState::Ready);
        let recorder = Recorder::start();
        let mut tone = Tone(0);
        let recorded = record_while(&recorder, 1.5, || {
            while sink.producer.as_ref().unwrap().slots() >= MIC_BLOCK_SAMPLES {
                sink.write_10ms(&tone.block());
            }
        });
        let level = sine_dbfs(&recorded[recorded.len() / 2..]);
        println!("ferryx_microphone_tone_dbfs={level:.2}");
        assert!(
            level > -9.0 && level < -3.0,
            "recorded tone at {level} dBFS"
        );
        drop(sink);
        assert_eq!(probe(), MicSinkState::Ready);
    }

    /// Plays the tone into the writer from another process until stdin closes.
    #[test]
    #[ignore = "helper process for the bleed test"]
    fn mic_writer_tone_child() {
        if std::env::var_os(CHILD_ENV).is_none() {
            return;
        }
        let mut sink = HalMicSink::open();
        assert_eq!(sink.state(), MicSinkState::Ready);
        let recorder = Recorder::start();
        let mut tone = Tone(0);
        let (stop_tx, stop_rx) = mpsc::channel();
        std::thread::spawn(move || {
            let _ = std::io::stdin().read(&mut [0u8; 1]);
            let _ = stop_tx.send(());
        });
        println!("CHILD_READY");
        std::io::stdout().flush().unwrap();
        while stop_rx.try_recv().is_err() {
            while sink.producer.as_ref().unwrap().slots() >= MIC_BLOCK_SAMPLES {
                sink.write_10ms(&tone.block());
            }
            recorder.next_chunk();
        }
    }

    /// The host process plays into the writer while ScreenCaptureKit captures
    /// host audio: the host's own output must stay out of what guests hear.
    #[test]
    #[ignore = "needs the FerryxMic plug-in installed and Screen Recording permission"]
    fn mic_writer_audio_does_not_bleed_into_screen_capture() {
        let display = ScreenCapture::display_info().expect("a display");
        let (capture, outputs) = ScreenCapture::start(CaptureConfig {
            display_id: None,
            width: display.pixel_width.min(640),
            height: display.pixel_height.min(360),
            frames_per_second: 5,
            capture_audio: true,
        })
        .expect("ScreenCaptureKit capture");
        let recorder = Recorder::start();
        let drain_sck = |captured: &mut Vec<f32>, packets: &mut usize| {
            while outputs.video.try_recv().is_ok() {}
            for event in outputs.audio.try_iter() {
                *packets += 1;
                captured.extend(sck_samples(event));
            }
        };

        // Control: another process plays the tone into the writer. Whether
        // ScreenCaptureKit hears it shows whether the exclusion is load-bearing.
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "virtual_mic_macos::tests::mic_writer_tone_child",
                "--ignored",
                "--nocapture",
            ])
            .env(CHILD_ENV, "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut ready = String::new();
        let mut child_out = child.stdout.take().unwrap();
        let mut byte = [0u8; 1];
        while !ready.contains("CHILD_READY") {
            assert_eq!(child_out.read(&mut byte).unwrap(), 1, "tone child exited");
            ready.push(byte[0] as char);
        }
        let (mut control, mut control_packets) = (Vec::new(), 0);
        let child_recorded = record_while(&recorder, 2.0, || {
            drain_sck(&mut control, &mut control_packets)
        });
        drop(child.stdin.take());
        assert!(child.wait().unwrap().success(), "tone child failed");
        let child_level = sine_dbfs(&child_recorded[child_recorded.len() / 2..]);
        assert!(
            child_level > -9.0,
            "the child's tone reached the mic at {child_level} dBFS"
        );

        // ScreenCaptureKit hands audio over late, so the child's tone keeps
        // arriving after it exits: wait for 200 ms of silence first.
        let quiet_deadline = Instant::now() + QUIET_TIMEOUT;
        let mut quiet_samples = 0;
        while quiet_samples < 48_000 * 2 / 5 {
            let remaining = quiet_deadline
                .checked_duration_since(Instant::now())
                .expect("screen capture never went quiet after the child stopped");
            while outputs.video.try_recv().is_ok() {}
            let Ok(event) = outputs.audio.recv_timeout(remaining) else {
                continue;
            };
            let samples = sck_samples(event);
            if sine_dbfs(&samples) < -60.0 {
                quiet_samples += samples.len();
            } else {
                quiet_samples = 0;
            }
        }

        // The host itself plays the tone into the writer.
        let mut sink = HalMicSink::open();
        assert_eq!(sink.state(), MicSinkState::Ready);
        let mut tone = Tone(0);
        let (mut bleed, mut bleed_packets) = (Vec::new(), 0);
        let host_recorded = record_while(&recorder, 2.0, || {
            while sink.producer.as_ref().unwrap().slots() >= MIC_BLOCK_SAMPLES {
                sink.write_10ms(&tone.block());
            }
            drain_sck(&mut bleed, &mut bleed_packets);
        });
        let host_level = sine_dbfs(&host_recorded[host_recorded.len() / 2..]);
        let control_dbfs = sine_dbfs(&control);
        let bleed_dbfs = sine_dbfs(&bleed);
        println!(
            "sck_control_packets={control_packets} sck_control_dbfs={control_dbfs:.2} \
             sck_bleed_packets={bleed_packets} sck_bleed_dbfs={bleed_dbfs:.2} \
             writer_tone_dbfs={host_level:.2}"
        );
        capture.stop().unwrap();
        assert!(
            host_level > -9.0,
            "the host's tone reached the mic at {host_level} dBFS"
        );
        assert!(
            bleed_dbfs < -60.0,
            "the host's own microphone output bled into screen capture at {bleed_dbfs} dBFS"
        );
    }
}
