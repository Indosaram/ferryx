use std::collections::BTreeMap;
use std::mem::ManuallyDrop;
use std::ops::{Deref, DerefMut};
use std::ptr;
use std::slice;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{mpsc, Arc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use windows::core::Interface;
use windows::Win32::Foundation::{LUID, S_OK};
use windows::Win32::Graphics::Direct3D11::{ID3D11Device, ID3D11Texture2D};
use windows::Win32::Media::MediaFoundation::{
    eAVScenarioInfo_DisplayRemoting, CODECAPI_AVEncVideoForceKeyFrame,
    CODECAPI_AVEncVideoGradualIntraRefresh, CODECAPI_AVScenarioInfo, ICodecAPI, IMFActivate,
    IMFAttributes, IMFDXGIDeviceManager, IMFMediaEventGenerator, IMFShutdown, IMFTransform,
    METransformDrainComplete, METransformHaveOutput, METransformNeedInput, MFCreateAttributes,
    MFCreateDXGIDeviceManager, MFCreateDXGISurfaceBuffer, MFCreateMediaType, MFCreateMemoryBuffer,
    MFCreateSample, MFMediaType_Video, MFSampleExtension_CleanPoint, MFShutdown, MFTEnum2,
    MFTEnumEx, MFVideoFormat_NV12, MFVideoInterlace_Progressive, MFT_CATEGORY_VIDEO_ENCODER,
    MFT_ENUM_ADAPTER_LUID, MFT_ENUM_FLAG, MFT_ENUM_FLAG_HARDWARE, MFT_ENUM_FLAG_SORTANDFILTER,
    MFT_MESSAGE_COMMAND_DRAIN, MFT_MESSAGE_COMMAND_FLUSH, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING,
    MFT_MESSAGE_NOTIFY_END_OF_STREAM, MFT_MESSAGE_NOTIFY_START_OF_STREAM,
    MFT_MESSAGE_SET_D3D_MANAGER, MFT_OUTPUT_DATA_BUFFER, MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES,
    MFT_OUTPUT_STREAM_PROVIDES_SAMPLES, MFT_REGISTER_TYPE_INFO, MF_E_TRANSFORM_STREAM_CHANGE,
    MF_LOW_LATENCY, MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE,
    MF_MT_VIDEO_NOMINAL_RANGE, MF_MT_YUV_MATRIX, MF_TRANSFORM_ASYNC_UNLOCK,
};
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::Variant::VARIANT;

use super::capture_windows_gpu::GpuFrame;
use crate::encode_windows::{
    apply_bitrate_properties, apply_codec_properties, media_type_parameter_sets, nalu_type,
    negotiate_output_type, parameter_sets, parse_access_unit, sample_bytes, write_avcc,
    EncodeError, EncoderConfig, MediaFoundationRuntime, VideoCodec,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SchedulerAction {
    SubmitInput,
    ProcessOutput,
    Wait,
    Drained,
}

#[derive(Default)]
pub struct MftScheduler {
    pub need_input: u32,
    pub has_output: u32,
    pub draining: bool,
    pub drain_complete: bool,
    pub frame_duration_hns: i64,
    pub frame_counter: u64,
    pub in_flight: BTreeMap<i64, (Instant, Instant)>,
    /// Submitted frames the driver has not reported finished. `in_flight` cannot
    /// stand in for this: it keeps an entry whose output was empty or failed.
    unreported: usize,
    /// Fewest frames still unreported right after the driver finished one.
    fewest_unreported: Option<usize>,
}

impl MftScheduler {
    pub fn new(frame_duration_hns: i64) -> Self {
        Self {
            need_input: 0,
            has_output: 0,
            draining: false,
            drain_complete: false,
            frame_duration_hns,
            frame_counter: 0,
            in_flight: BTreeMap::new(),
            unreported: 0,
            fewest_unreported: None,
        }
    }

    pub fn on_event(&mut self, event_type: u32) {
        if event_type == METransformNeedInput.0 as u32 {
            self.on_need_input();
        } else if event_type == METransformHaveOutput.0 as u32 {
            self.on_have_output();
        } else if event_type == METransformDrainComplete.0 as u32 {
            self.on_drain_complete();
        }
    }

    pub fn on_need_input(&mut self) {
        self.need_input = self.need_input.saturating_add(1);
    }

    pub fn on_have_output(&mut self) {
        self.has_output = self.has_output.saturating_add(1);
        self.unreported = self.unreported.saturating_sub(1);
        self.fewest_unreported = Some(
            self.fewest_unreported
                .map_or(self.unreported, |fewest| fewest.min(self.unreported)),
        );
    }

    /// The last output event announced a new format, not a finished frame: the
    /// driver reports that frame again once the new type is set.
    pub fn on_stream_change(&mut self) {
        self.unreported += 1;
    }

    /// The encoder has finished frames but never all of them, so it may be
    /// keeping some back until more input or a drain arrives.
    fn may_hold_frames(&self) -> bool {
        self.fewest_unreported.is_some_and(|fewest| fewest > 0)
    }

    pub fn on_drain_complete(&mut self) {
        self.drain_complete = true;
    }

    pub fn next_sample_time(&mut self) -> i64 {
        let time = self.frame_counter as i64 * self.frame_duration_hns;
        self.frame_counter += 1;
        time
    }

    pub fn register_input(
        &mut self,
        timestamp: i64,
        capture_at: Instant,
        encode_started_at: Instant,
    ) {
        self.need_input = self.need_input.saturating_sub(1);
        self.unreported += 1;
        self.in_flight
            .insert(timestamp, (capture_at, encode_started_at));
    }

    pub fn take_output_timing(&mut self, timestamp: i64) -> Option<(Instant, Instant)> {
        self.in_flight.remove(&timestamp).or_else(|| {
            let oldest_key = self.in_flight.keys().next().copied()?;
            self.in_flight.remove(&oldest_key)
        })
    }

    pub fn decide(&self, has_pending_frame: bool) -> SchedulerAction {
        if self.has_output > 0 {
            SchedulerAction::ProcessOutput
        } else if self.need_input > 0 && has_pending_frame && !self.draining {
            SchedulerAction::SubmitInput
        } else if self.draining && self.drain_complete {
            SchedulerAction::Drained
        } else {
            SchedulerAction::Wait
        }
    }
}

// SAFETY: asynchronous hardware MFT event generators are free-threaded. The
// event worker is the sole GetEvent consumer; shutdown remains on the owner.
struct MftEventSource(IMFMediaEventGenerator);
unsafe impl Send for MftEventSource {}
impl MftEventSource {
    /// The outer error ends the event stream. The inner one is a failure the
    /// encoder reported; frames in flight can still finish after it.
    fn next(&self) -> windows::core::Result<windows::core::Result<u32>> {
        // SAFETY: this wrapper is used by exactly one event consumer.
        unsafe {
            let event = self.0.GetEvent(
                windows::Win32::Media::MediaFoundation::MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS(0),
            )?;
            Ok(event
                .GetStatus()
                .and_then(|status| status.ok())
                .and_then(|()| event.GetType()))
        }
    }
}

/// Failed codec negotiation must shut down the activation before trying fallback.
struct NegotiatingTransform(Option<(IMFTransform, IMFActivate)>);
impl Drop for NegotiatingTransform {
    fn drop(&mut self) {
        if let Some((transform, activate)) = &self.0 {
            // SAFETY: no worker has taken ownership during negotiation.
            unsafe {
                if let Ok(shutdown) = transform.cast::<IMFShutdown>() {
                    let _ = shutdown.Shutdown();
                }
                let _ = activate.ShutdownObject();
            }
        }
    }
}

/// How long teardown waits for frames in flight. A frame normally finishes within
/// a few tens of milliseconds, and the wait ends with its completion event.
const FRAMES_LIMIT: Duration = Duration::from_millis(500);
/// The same wait for an encoder that may hold frames back until it is drained.
const HELD_FRAMES_LIMIT: Duration = Duration::from_millis(100);
/// Each wait of a parked encoder, away from the encode thread.
const PARKED_LIMIT: Duration = Duration::from_secs(5);
/// Hardware encoding is refused while this many encoders are parked.
const MAX_PARKED: usize = 8;

/// Encoders kept alive because the driver may still use them.
static PARKED: AtomicUsize = AtomicUsize::new(0);

/// What teardown needs from an asynchronous encoder.
trait AsyncEncoder: Send + 'static {
    fn scheduler(&mut self) -> &mut MftScheduler;
    /// Waits for the next driver event; `None` once `deadline` passes or no
    /// further event can arrive.
    fn next_event(&mut self, deadline: Instant) -> Option<windows::core::Result<u32>>;
    fn take_output(&mut self) -> Result<Option<crate::encode_windows::EncodedFrame>, EncodeError>;
    fn drain(&mut self);
    /// Moves ownership of the running encoder to the calling thread.
    fn adopt(&mut self) -> Result<(), EncodeError>;
    /// Stops and releases the encoder. No frame may be in flight.
    fn shut_down(self);
}

/// Handles driver events until `quiet` holds. Returns false if it does not by `deadline`.
fn wait_for_driver<E: AsyncEncoder>(
    encoder: &mut E,
    deadline: Instant,
    quiet: fn(&MftScheduler) -> bool,
    mut deliver: impl FnMut(crate::encode_windows::EncodedFrame),
) -> bool {
    let mut collecting = true;
    loop {
        while collecting && encoder.scheduler().has_output > 0 {
            match encoder.take_output() {
                Ok(Some(frame)) => deliver(frame),
                Ok(None) => {}
                Err(error) => {
                    tracing::warn!(%error, "encoder output lost during teardown");
                    collecting = false;
                }
            }
        }
        if quiet(encoder.scheduler()) {
            return true;
        }
        match encoder.next_event(deadline) {
            Some(Ok(event_type)) => encoder.scheduler().on_event(event_type),
            Some(Err(error)) => tracing::warn!(%error, "encoder failure during teardown"),
            None => return false,
        }
    }
}

/// Releases `encoder` once no frame is in flight. The NVIDIA driver destroys the
/// lock its completion callback waits on if the encoder goes first, so an encoder
/// that is still busy at `deadline` is parked instead.
fn tear_down<E: AsyncEncoder>(
    mut encoder: E,
    deadline: Instant,
    parked_limit: Duration,
    parked: &'static AtomicUsize,
) -> Option<JoinHandle<()>> {
    let settled = wait_for_driver(&mut encoder, deadline, |s| s.unreported == 0, drop);
    if settled {
        encoder.shut_down();
        return None;
    }

    let unreported = encoder.scheduler().unreported;
    let count = parked.fetch_add(1, Ordering::AcqRel) + 1;
    crate::host_log(&format!(
        "hardware encoder: {unreported} frame(s) still encoding at teardown; keeping the encoder alive ({count} kept)"
    ));
    // Neither a failed spawn nor a panic may release the encoder.
    let mut encoder = ManuallyDrop::new(encoder);
    let spawned = std::thread::Builder::new()
        .name("maho-win-encode-parked".into())
        .spawn(move || {
            if let Err(error) = encoder.adopt() {
                crate::host_log(&format!(
                    "hardware encoder: kept until this process exits: {error}"
                ));
                return;
            }
            let first_limit = if encoder.scheduler().may_hold_frames() {
                parked_limit.min(FRAMES_LIMIT)
            } else {
                parked_limit
            };
            let mut quiet = wait_for_driver(
                &mut *encoder,
                Instant::now() + first_limit,
                |s| s.unreported == 0,
                drop,
            );
            if !quiet {
                // Only a drain makes an encoder give up frames it holds back.
                encoder.drain();
                quiet = wait_for_driver(
                    &mut *encoder,
                    Instant::now() + parked_limit,
                    |s| s.unreported == 0 && s.drain_complete,
                    drop,
                );
            }
            if quiet {
                ManuallyDrop::into_inner(encoder).shut_down();
                let count = parked.fetch_sub(1, Ordering::AcqRel) - 1;
                crate::host_log(&format!(
                    "hardware encoder: released after its last frame ({count} kept)"
                ));
            } else {
                crate::host_log(
                    "hardware encoder: frames never finished; kept until this process exits",
                );
            }
        });
    match spawned {
        Ok(thread) => Some(thread),
        Err(error) => {
            crate::host_log(&format!(
                "hardware encoder: kept until this process exits: {error}"
            ));
            None
        }
    }
}

/// Owns the running encoder and tears it down on every exit path.
pub struct HwMftEncoder {
    mft: ManuallyDrop<HwMft>,
    settle_deadline: Option<Instant>,
}

impl Deref for HwMftEncoder {
    type Target = HwMft;
    fn deref(&self) -> &HwMft {
        &self.mft
    }
}

impl DerefMut for HwMftEncoder {
    fn deref_mut(&mut self) -> &mut HwMft {
        &mut self.mft
    }
}

pub struct HwMft {
    transform: IMFTransform,
    activate: IMFActivate,
    _dxgi_manager: IMFDXGIDeviceManager,
    events: mpsc::Receiver<windows::core::Result<u32>>,
    event_thread: Option<JoinHandle<()>>,
    in_flight_frames: BTreeMap<i64, GpuFrame>,
    codec_api: Option<ICodecAPI>,
    config: EncoderConfig,
    parameter_sets: Vec<Vec<u8>>,
    pub scheduler: MftScheduler,
    force_keyframe: bool,
    /// Fixed until the output type changes; cleared on `MF_E_TRANSFORM_STREAM_CHANGE`.
    output_stream_info: Option<windows::Win32::Media::MediaFoundation::MFT_OUTPUT_STREAM_INFO>,
    /// Declared last: every Media Foundation object is released before it.
    runtime: MediaFoundationRuntime,
}

// SAFETY: the asynchronous MFT and its Media Foundation objects are free-threaded.
// `runtime` is the only thread-bound field; `adopt` replaces it on the new thread
// before anything can drop it there.
unsafe impl Send for HwMft {}

impl HwMftEncoder {
    pub fn new_with_notifier(
        d3d11_device: &ID3D11Device,
        adapter_luid: LUID,
        config: EncoderConfig,
        notify: Arc<dyn Fn() + Send + Sync>,
    ) -> Result<Self, EncodeError> {
        let config = config.validate()?;
        let parked = PARKED.load(Ordering::Acquire);
        if parked >= MAX_PARKED {
            crate::host_log(&format!(
                "hardware encoder: refused, {parked} earlier encoders never finished their frames"
            ));
            return Err(EncodeError::TransformUnavailable(config.preferred_codec));
        }
        let mut candidates = vec![config.preferred_codec];
        if config.preferred_codec != VideoCodec::H264 {
            candidates.push(VideoCodec::H264);
        }
        let mut last_error = EncodeError::TransformUnavailable(config.preferred_codec);
        for codec in candidates {
            match Self::new_codec(
                d3d11_device,
                adapter_luid,
                EncoderConfig {
                    preferred_codec: codec,
                    ..config
                },
                Arc::clone(&notify),
            ) {
                Ok(encoder) => return Ok(encoder),
                Err(error) => {
                    tracing::warn!(?codec, %error, "hardware codec negotiation failed");
                    last_error = error;
                }
            }
        }
        Err(last_error)
    }

    fn new_codec(
        d3d11_device: &ID3D11Device,
        adapter_luid: LUID,
        config: EncoderConfig,
        notify: Arc<dyn Fn() + Send + Sync>,
    ) -> Result<Self, EncodeError> {
        let runtime = MediaFoundationRuntime::start()?;
        let duration_hns = 10_000_000_i64 / i64::from(config.fps.max(1));

        let mut negotiation = NegotiatingTransform(Some(enumerate_hw_mft(
            adapter_luid,
            config.preferred_codec,
        )?));
        let (transform, _) = negotiation.0.as_ref().unwrap();

        // SAFETY: GetAttributes returns the MFT attribute store.
        let attributes: IMFAttributes = unsafe { transform.GetAttributes()? };
        // SAFETY: MF_TRANSFORM_ASYNC_UNLOCK enables asynchronous MFT processing.
        unsafe {
            attributes.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1)?;
        }

        let mut reset_token = 0;
        let mut dxgi_manager: Option<IMFDXGIDeviceManager> = None;
        // SAFETY: MFCreateDXGIDeviceManager creates DXGI device manager for MFT hardware acceleration.
        unsafe {
            MFCreateDXGIDeviceManager(&mut reset_token, &mut dxgi_manager)?;
        }
        let dxgi_manager = dxgi_manager.ok_or_else(|| {
            EncodeError::MediaFoundation(windows::core::Error::from_hresult(
                windows::Win32::Foundation::E_FAIL,
            ))
        })?;
        // SAFETY: ResetDevice binds the capture D3D11 device to the DXGI device manager.
        unsafe {
            dxgi_manager.ResetDevice(d3d11_device, reset_token)?;
        }
        let manager_unknown: windows::core::IUnknown = dxgi_manager.cast()?;
        // SAFETY: transmute_copy borrows the raw IUnknown pointer as usize parameter for ProcessMessage.
        let param = unsafe {
            core::mem::transmute_copy::<windows::core::IUnknown, usize>(&manager_unknown)
        };
        // SAFETY: ProcessMessage passes D3D device manager interface to the hardware MFT.
        unsafe {
            transform.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, param)?;
        }

        let codec_api: Option<ICodecAPI> = transform.cast().ok();
        // Recovery is always ForceKeyFrame (IDR); see docs/encoder-recovery.md.
        // CODECAPI_AVEncVideoGradualIntraRefresh is declared only as UINT32 and
        // its value meaning is undocumented, so it is observed read-only and
        // logged raw: never written, decoded, or used to choose recovery.
        if let Some(api) = &codec_api {
            log_gradual_intra_refresh_probe(api);
        } else {
            tracing::info!("recovery: on-demand IDR; encoder exposes no ICodecAPI");
        }
        if let Some(api) = &codec_api {
            apply_codec_properties(api, config);
            apply_bitrate_properties(api, config.bitrate)?;
            let scenario_val = VARIANT::from(eAVScenarioInfo_DisplayRemoting.0 as u32);
            // SAFETY: SetValue on ICodecAPI sets low-latency display remoting profile.
            unsafe {
                let _ = api.SetValue(&CODECAPI_AVScenarioInfo, &scenario_val);
            }
        }

        // SAFETY: MF_LOW_LATENCY enables zero-buffering low latency encoding mode.
        unsafe {
            let _ = attributes.SetUINT32(&MF_LOW_LATENCY, 1);
        }

        let output_type = negotiate_output_type(
            transform,
            codec_api.as_ref(),
            config.preferred_codec,
            config,
        )?;

        // SAFETY: MFCreateMediaType creates an unconfigured media type descriptor.
        let input_type = unsafe { MFCreateMediaType()? };
        // SAFETY: SetGUID / SetUINT64 / SetUINT32 configure input media type properties for NV12 video.
        unsafe {
            input_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            input_type.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)?;
            input_type.SetUINT64(
                &windows::Win32::Media::MediaFoundation::MF_MT_FRAME_SIZE,
                (u64::from(config.width) << 32) | u64::from(config.height),
            )?;
            input_type.SetUINT64(
                &windows::Win32::Media::MediaFoundation::MF_MT_FRAME_RATE,
                (u64::from(config.fps) << 32) | 1,
            )?;
            input_type.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
            input_type.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, 1)?;
            input_type.SetUINT32(&MF_MT_YUV_MATRIX, 2)?;
            transform.SetInputType(0, &input_type, 0)?;
        }

        let parameter_sets = media_type_parameter_sets(&output_type, config.preferred_codec);

        // SAFETY: ProcessMessage notifies encoder streaming lifecycle.
        unsafe {
            transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
        }

        let event_generator = MftEventSource(transform.cast()?);
        let (event_tx, events) = mpsc::channel();
        // Blocking GetEvent runs off the encode worker. Shutdown wakes it before join.
        let event_thread = std::thread::spawn(move || {
            let _com = match MediaFoundationRuntime::start() {
                Ok(runtime) => runtime,
                Err(error) => {
                    if let EncodeError::MediaFoundation(error) = error {
                        let _ = event_tx.send(Err(error));
                    }
                    notify();
                    return;
                }
            };
            loop {
                // SAFETY: the asynchronous MFT supports a single blocking event consumer.
                let (event, ended) = match event_generator.next() {
                    Ok(event) => (event, false),
                    Err(error) => (Err(error), true),
                };
                if event_tx.send(event).is_err() {
                    break;
                }
                notify();
                if ended {
                    break;
                }
            }
        });

        let (transform, activate) = negotiation.0.take().unwrap();
        Ok(Self {
            mft: ManuallyDrop::new(HwMft {
                transform,
                activate,
                _dxgi_manager: dxgi_manager,
                events,
                event_thread: Some(event_thread),
                in_flight_frames: BTreeMap::new(),
                codec_api,
                config,
                parameter_sets,
                scheduler: MftScheduler::new(duration_hns),
                force_keyframe: true,
                output_stream_info: None,
                runtime,
            }),
            settle_deadline: None,
        })
    }

    /// Hands over the output of the frames in flight. Dropping the encoder shares
    /// this wait's deadline, so teardown never waits twice.
    pub fn settle(&mut self, deliver: impl FnMut(crate::encode_windows::EncodedFrame)) {
        let deadline = self.settle_deadline();
        wait_for_driver(&mut *self.mft, deadline, |s| s.unreported == 0, deliver);
    }

    fn settle_deadline(&mut self) -> Instant {
        let limit = if self.mft.scheduler.may_hold_frames() {
            HELD_FRAMES_LIMIT
        } else {
            FRAMES_LIMIT
        };
        *self
            .settle_deadline
            .get_or_insert_with(|| Instant::now() + limit)
    }
}

impl HwMft {
    pub fn codec(&self) -> VideoCodec {
        self.config.preferred_codec
    }

    pub fn submit_frame(
        &mut self,
        frame: &GpuFrame,
        encode_started_at: Instant,
    ) -> Result<(), EncodeError> {
        tracing::trace!(
            capture_id = frame.capture_id,
            "submitting GPU capture surface"
        );
        let sample_time = self.scheduler.next_sample_time();
        let duration = self.scheduler.frame_duration_hns;

        // SAFETY: MFCreateDXGISurfaceBuffer creates a media buffer wrapping an ID3D11Texture2D.
        let media_buffer = unsafe {
            MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, frame.texture.as_ref(), 0, false)?
        };

        // SAFETY: MFCreateSample allocates an IMFMediaSample.
        let sample = unsafe { MFCreateSample()? };

        // SAFETY: Adding surface buffer and setting sample timestamp/duration.
        unsafe {
            sample.AddBuffer(&media_buffer)?;
            sample.SetSampleTime(sample_time)?;
            sample.SetSampleDuration(duration)?;
        }

        let is_key = self.force_keyframe;
        if is_key {
            if let Some(api) = &self.codec_api {
                let value = VARIANT::from(1_u32);
                // SAFETY: SetValue on ICodecAPI forces keyframe on next submitted frame.
                unsafe {
                    api.SetValue(&CODECAPI_AVEncVideoForceKeyFrame, &value)?;
                }
            }
        }

        // SAFETY: ProcessInput submits the DXGI surface sample into MFT stream 0.
        unsafe {
            self.transform.ProcessInput(0, &sample, 0)?;
        }

        if is_key {
            self.force_keyframe = false;
        }
        self.in_flight_frames.insert(sample_time, frame.clone());
        self.scheduler
            .register_input(sample_time, frame.captured_at, encode_started_at);
        Ok(())
    }

    pub fn take_output(
        &mut self,
    ) -> Result<Option<crate::encode_windows::EncodedFrame>, EncodeError> {
        let stream_info = match self.output_stream_info {
            Some(info) => info,
            None => {
                // SAFETY: GetOutputStreamInfo queries whether the MFT provides output samples.
                let info = unsafe { self.transform.GetOutputStreamInfo(0)? };
                self.output_stream_info = Some(info);
                info
            }
        };
        let provides_sample = stream_info.dwFlags
            & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32
                | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0 as u32)
            != 0;

        let sample = if provides_sample {
            None
        } else {
            // SAFETY: Allocate sample buffer if MFT does not provide its own.
            let sample = unsafe { MFCreateSample()? };
            let buffer = unsafe { MFCreateMemoryBuffer(stream_info.cbSize.max(1))? };
            unsafe { sample.AddBuffer(&buffer)? };
            Some(sample)
        };

        let mut output_buffer = [MFT_OUTPUT_DATA_BUFFER {
            dwStreamID: 0,
            pSample: ManuallyDrop::new(sample),
            dwStatus: 0,
            pEvents: ManuallyDrop::new(None),
        }];

        let mut status = 0;
        // SAFETY: ProcessOutput retrieves encoded sample from the hardware MFT.
        let res = unsafe {
            self.transform
                .ProcessOutput(0, &mut output_buffer, &mut status)
        };
        self.scheduler.has_output = self.scheduler.has_output.saturating_sub(1);

        // SAFETY: ManuallyDrop::take extracts owned COM pointers from the output struct.
        let sample = unsafe { ManuallyDrop::take(&mut output_buffer[0].pSample) };
        let _events = unsafe { ManuallyDrop::take(&mut output_buffer[0].pEvents) };

        match res {
            Ok(()) => {}
            Err(error) => {
                if error.code() == MF_E_TRANSFORM_STREAM_CHANGE {
                    self.output_stream_info = None;
                    self.scheduler.on_stream_change();
                    // SAFETY: Re-query output type on dynamic stream format change.
                    let available_type = unsafe { self.transform.GetOutputAvailableType(0, 0)? };
                    unsafe {
                        self.transform.SetOutputType(0, &available_type, 0)?;
                    }
                    return Ok(None);
                }
                return Err(error.into());
            }
        }

        let Some(sample) = sample else {
            return Ok(None);
        };

        // SAFETY: GetUINT32 checks clean point keyframe flag.
        let sample_clean_point =
            unsafe { sample.GetUINT32(&MFSampleExtension_CleanPoint).unwrap_or(0) } == 1;

        // SAFETY: GetSampleTime retrieves presentation timestamp.
        let timestamp_hns = unsafe { sample.GetSampleTime()? };
        // B-frames are disabled, so output releases the corresponding input surface.
        self.in_flight_frames.remove(&timestamp_hns);
        let timing = self.scheduler.take_output_timing(timestamp_hns);
        let (capture_at, encode_started_at) = timing.unwrap_or((Instant::now(), Instant::now()));

        let bytes = sample_bytes(&sample)?;
        let mut nalus = parse_access_unit(&bytes)?;
        let is_key_frame = sample_clean_point
            || nalus.iter().any(|nalu| {
                matches!(
                    (
                        self.config.preferred_codec,
                        nalu_type(nalu, self.config.preferred_codec)
                    ),
                    (VideoCodec::H264, Some(5)) | (VideoCodec::Hevc, Some(16..=21))
                )
            });

        if is_key_frame {
            let fresh = parameter_sets(&nalus, self.config.preferred_codec);
            if !fresh.is_empty() {
                self.parameter_sets = fresh;
            }
            if !self.parameter_sets.is_empty() {
                let present_types: Vec<u8> = nalus
                    .iter()
                    .filter_map(|nalu| nalu_type(nalu, self.config.preferred_codec))
                    .collect();
                let mut prefixed = Vec::new();
                for parameter_set in &self.parameter_sets {
                    let Some(kind) = nalu_type(parameter_set, self.config.preferred_codec) else {
                        continue;
                    };
                    if !present_types.contains(&kind) {
                        prefixed.push(parameter_set.as_slice());
                    }
                }
                prefixed.append(&mut nalus);
                nalus = prefixed;
            }
        }

        let data = write_avcc(&nalus)?;

        Ok(Some(crate::encode_windows::EncodedFrame {
            data,
            is_key_frame,
            timestamp_hns,
            codec: self.config.preferred_codec,
            capture_at,
            encode_started_at,
            encode_completed_at: Instant::now(),
        }))
    }

    pub fn force_key_frame(&mut self) -> bool {
        // Startup/restarts bypass the session's reactive IDR budget.
        self.force_keyframe = true;
        true
    }

    pub fn update_bitrate(&mut self, bitrate: u32) -> Result<(), EncodeError> {
        if bitrate == 0 {
            return Err(EncodeError::InvalidConfiguration);
        }
        if bitrate == self.config.bitrate {
            return Ok(());
        }
        let api = self
            .codec_api
            .as_ref()
            .ok_or(EncodeError::BitrateControlUnavailable)?;
        apply_bitrate_properties(api, bitrate)?;
        self.config.bitrate = bitrate;
        Ok(())
    }

    pub fn pump_events(&mut self) -> Result<bool, EncodeError> {
        let mut any_event = false;
        for event in self.events.try_iter() {
            any_event = true;
            self.scheduler.on_event(event?);
        }
        Ok(any_event)
    }
}

impl AsyncEncoder for HwMft {
    fn scheduler(&mut self) -> &mut MftScheduler {
        &mut self.scheduler
    }

    fn next_event(&mut self, deadline: Instant) -> Option<windows::core::Result<u32>> {
        let remaining = deadline.saturating_duration_since(Instant::now());
        self.events.recv_timeout(remaining).ok()
    }

    fn take_output(&mut self) -> Result<Option<crate::encode_windows::EncodedFrame>, EncodeError> {
        HwMft::take_output(self)
    }

    fn adopt(&mut self) -> Result<(), EncodeError> {
        let here = MediaFoundationRuntime::start()?;
        // The old runtime's COM initialization belongs to the thread that made it,
        // so return only its Media Foundation reference. That thread is ending.
        std::mem::forget(std::mem::replace(&mut self.runtime, here));
        // SAFETY: balances the MFStartup of the runtime forgotten above.
        unsafe {
            let _ = MFShutdown();
        }
        Ok(())
    }

    fn drain(&mut self) {
        self.scheduler.draining = true;
        // SAFETY: ProcessMessage notifies end of stream and commands drain.
        unsafe {
            let _ = self
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
            let _ = self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0);
        }
    }

    fn shut_down(mut self) {
        // SAFETY: Flushes transform, cleanly shuts down MFT via IMFShutdown, detaches
        // DXGI device manager, and shuts down the activation object to release driver worker threads.
        unsafe {
            let _ = self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
            if let Ok(shutdown) = self.transform.cast::<IMFShutdown>() {
                let _ = shutdown.Shutdown();
            }
            let _ = self
                .transform
                .ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, 0);
            let _ = self.activate.ShutdownObject();
        }
        if let Some(thread) = self.event_thread.take() {
            if thread.join().is_err() {
                tracing::warn!("MFT event thread panicked");
            }
        }
    }
}

impl Drop for HwMftEncoder {
    fn drop(&mut self) {
        let deadline = self.settle_deadline();
        // SAFETY: `mft` is taken once, here, and never used again.
        let mft = unsafe { ManuallyDrop::take(&mut self.mft) };
        // A parked encoder finishes on its own thread; nothing waits for it.
        let _ = tear_down(mft, deadline, PARKED_LIMIT, &PARKED);
    }
}

/// Logs what the encoder reports for `CODECAPI_AVEncVideoGradualIntraRefresh`
/// using only query calls. Values are raw UINT32s: their meaning is not
/// documented by Microsoft, so nothing here interprets them.
fn log_gradual_intra_refresh_probe(api: &ICodecAPI) {
    let key = &CODECAPI_AVEncVideoGradualIntraRefresh;
    // SAFETY: query-only ICodecAPI calls on the owning thread.
    let supported = unsafe { api.IsSupported(key) }.is_ok();
    let modifiable = supported && unsafe { api.IsModifiable(key) } == S_OK;
    let raw_values = if supported {
        gradual_intra_refresh_raw_values(api)
    } else {
        None
    };
    tracing::info!(
        supported,
        modifiable,
        raw_values = ?raw_values,
        "recovery: on-demand IDR; CODECAPI_AVEncVideoGradualIntraRefresh probed read-only, not enabled"
    );
}

fn gradual_intra_refresh_raw_values(api: &ICodecAPI) -> Option<Vec<u32>> {
    let mut values: *mut VARIANT = ptr::null_mut();
    let mut count = 0_u32;
    // SAFETY: on success the caller owns `count` CoTaskMem-allocated VARIANTs.
    unsafe {
        api.GetParameterValues(
            &CODECAPI_AVEncVideoGradualIntraRefresh,
            &mut values,
            &mut count,
        )
    }
    .ok()?;
    if values.is_null() {
        return None;
    }
    // SAFETY: `values` points to `count` initialized VARIANTs; each is cleared
    // via drop_in_place (VariantClear) before the array itself is freed.
    unsafe {
        let entries = slice::from_raw_parts_mut(values, count as usize);
        let raw = entries
            .iter()
            .filter_map(|value| u32::try_from(value).ok())
            .collect();
        for entry in entries.iter_mut() {
            ptr::drop_in_place(entry);
        }
        CoTaskMemFree(Some(values.cast()));
        Some(raw)
    }
}

fn enumerate_hw_mft(
    adapter_luid: LUID,
    codec: VideoCodec,
) -> Result<(IMFTransform, IMFActivate), EncodeError> {
    let input_type = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: MFVideoFormat_NV12,
    };
    let output_type = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: codec.media_subtype(),
    };

    let mut attrs = None;
    // SAFETY: MFCreateAttributes allocates attribute store for MFTEnum2 filtering.
    unsafe {
        MFCreateAttributes(&mut attrs, 1)?;
    }
    let attrs = attrs.unwrap();
    // SAFETY: Converting LUID reference to byte slice.
    let luid_slice = unsafe {
        slice::from_raw_parts(
            &adapter_luid as *const LUID as *const u8,
            core::mem::size_of::<LUID>(),
        )
    };
    // SAFETY: Setting adapter LUID blob filter on attribute store.
    unsafe {
        attrs.SetBlob(&MFT_ENUM_ADAPTER_LUID, luid_slice)?;
    }

    let flags = MFT_ENUM_FLAG(MFT_ENUM_FLAG_HARDWARE.0 | MFT_ENUM_FLAG_SORTANDFILTER.0);
    let mut activations: *mut Option<IMFActivate> = ptr::null_mut();
    let mut count = 0;

    // SAFETY: MFTEnum2 enumerates matching hardware encoder transforms.
    let res = unsafe {
        MFTEnum2(
            MFT_CATEGORY_VIDEO_ENCODER,
            flags,
            Some(&input_type),
            Some(&output_type),
            &attrs,
            &mut activations,
            &mut count,
        )
    };

    let mut selected = None;
    if res.is_ok() && count > 0 && !activations.is_null() {
        // SAFETY: Creating mutable slice over CoTaskMem-allocated IMFActivate array.
        let entries = unsafe { slice::from_raw_parts_mut(activations, count as usize) };
        for entry in entries.iter_mut() {
            if let Some(activate) = entry.take() {
                if selected.is_none() {
                    // SAFETY: ActivateObject instantiates the hardware MFT transform.
                    if let Ok(transform) = unsafe { activate.ActivateObject::<IMFTransform>() } {
                        selected = Some((transform, activate));
                    }
                }
            }
        }
        // SAFETY: Freeing CoTaskMem-allocated activation array.
        unsafe {
            CoTaskMemFree(Some(activations.cast()));
        }
    }

    if let Some((transform, activate)) = selected {
        return Ok((transform, activate));
    }

    let mut activations_ex: *mut Option<IMFActivate> = ptr::null_mut();
    let mut count_ex = 0;
    // SAFETY: Fallback MFTEnumEx without adapter LUID filter if MFTEnum2 returned none.
    unsafe {
        MFTEnumEx(
            MFT_CATEGORY_VIDEO_ENCODER,
            flags,
            Some(&input_type),
            Some(&output_type),
            &mut activations_ex,
            &mut count_ex,
        )?;
    }
    if count_ex > 0 && !activations_ex.is_null() {
        // SAFETY: Creating mutable slice over CoTaskMem-allocated IMFActivate array.
        let entries = unsafe { slice::from_raw_parts_mut(activations_ex, count_ex as usize) };
        for entry in entries.iter_mut() {
            if let Some(activate) = entry.take() {
                if selected.is_none() {
                    // SAFETY: ActivateObject instantiates the hardware MFT transform.
                    if let Ok(transform) = unsafe { activate.ActivateObject::<IMFTransform>() } {
                        selected = Some((transform, activate));
                    }
                }
            }
        }
        // SAFETY: Freeing CoTaskMem-allocated activation array.
        unsafe {
            CoTaskMemFree(Some(activations_ex.cast()));
        }
    }

    selected.ok_or(EncodeError::TransformUnavailable(codec))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scheduler_initial_state_and_wait() {
        let scheduler = MftScheduler::new(166_666);
        assert_eq!(scheduler.need_input, 0);
        assert_eq!(scheduler.has_output, 0);
        assert_eq!(scheduler.decide(false), SchedulerAction::Wait);
        assert_eq!(scheduler.decide(true), SchedulerAction::Wait);
    }

    #[test]
    fn scheduler_need_input_triggers_submission() {
        let mut scheduler = MftScheduler::new(166_666);
        scheduler.on_need_input();
        assert_eq!(scheduler.need_input, 1);
        assert_eq!(scheduler.decide(false), SchedulerAction::Wait);
        assert_eq!(scheduler.decide(true), SchedulerAction::SubmitInput);
    }

    #[test]
    fn scheduler_output_preempts_input() {
        let mut scheduler = MftScheduler::new(166_666);
        scheduler.on_need_input();
        scheduler.on_have_output();
        assert_eq!(scheduler.decide(true), SchedulerAction::ProcessOutput);
        assert_eq!(scheduler.decide(false), SchedulerAction::ProcessOutput);
    }

    #[test]
    fn scheduler_timestamp_registration_and_fallback() {
        let mut scheduler = MftScheduler::new(166_666);
        let t0 = Instant::now();
        let t1 = t0 + Duration::from_millis(1);
        let s0 = scheduler.next_sample_time();
        assert_eq!(s0, 0);
        let s1 = scheduler.next_sample_time();
        assert_eq!(s1, 166_666);

        scheduler.on_need_input();
        assert_eq!(scheduler.need_input, 1);
        scheduler.register_input(s0, t0, t1);
        assert_eq!(scheduler.need_input, 0);
        assert_eq!(scheduler.in_flight.len(), 1);

        scheduler.on_have_output();
        assert_eq!(scheduler.has_output, 1);
        let timing = scheduler.take_output_timing(s0);
        assert_eq!(timing, Some((t0, t1)));
        assert_eq!(scheduler.in_flight.len(), 0);

        scheduler.register_input(s1, t0, t1);
        let fallback_timing = scheduler.take_output_timing(999_999);
        assert_eq!(fallback_timing, Some((t0, t1)));
        assert_eq!(scheduler.in_flight.len(), 0);
    }

    #[test]
    fn scheduler_drain_lifecycle() {
        let mut scheduler = MftScheduler::new(166_666);
        scheduler.draining = true;
        assert_eq!(scheduler.decide(true), SchedulerAction::Wait);
        scheduler.on_drain_complete();
        assert_eq!(scheduler.decide(true), SchedulerAction::Drained);
    }

    #[test]
    fn scheduler_counts_multiple_need_input_events() {
        let mut scheduler = MftScheduler::new(166_666);
        let now = Instant::now();
        scheduler.on_need_input();
        scheduler.on_need_input();
        assert_eq!(scheduler.need_input, 2);

        assert_eq!(scheduler.decide(true), SchedulerAction::SubmitInput);
        let s0 = scheduler.next_sample_time();
        scheduler.register_input(s0, now, now);
        assert_eq!(scheduler.need_input, 1);

        assert_eq!(scheduler.decide(true), SchedulerAction::SubmitInput);
        let s1 = scheduler.next_sample_time();
        scheduler.register_input(s1, now, now);
        assert_eq!(scheduler.need_input, 0);

        assert_eq!(scheduler.decide(true), SchedulerAction::Wait);
    }

    #[test]
    fn scheduler_counts_multiple_have_output_events() {
        let mut scheduler = MftScheduler::new(166_666);
        let now = Instant::now();
        let s0 = scheduler.next_sample_time();
        let s1 = scheduler.next_sample_time();
        scheduler.register_input(s0, now, now);
        scheduler.register_input(s1, now, now);

        scheduler.on_have_output();
        scheduler.on_have_output();
        assert_eq!(scheduler.has_output, 2);

        assert_eq!(scheduler.decide(true), SchedulerAction::ProcessOutput);
        scheduler.has_output = scheduler.has_output.saturating_sub(1);
        assert_eq!(scheduler.take_output_timing(s0), Some((now, now)));
        assert_eq!(scheduler.has_output, 1);

        assert_eq!(scheduler.decide(true), SchedulerAction::ProcessOutput);
        scheduler.has_output = scheduler.has_output.saturating_sub(1);
        assert_eq!(scheduler.take_output_timing(s1), Some((now, now)));
        assert_eq!(scheduler.has_output, 0);

        assert_eq!(scheduler.decide(true), SchedulerAction::Wait);
    }

    #[test]
    fn scheduler_counts_frames_until_the_driver_reports_them() {
        let mut scheduler = MftScheduler::new(166_666);
        let now = Instant::now();
        for _ in 0..2 {
            let time = scheduler.next_sample_time();
            scheduler.register_input(time, now, now);
        }
        assert_eq!(scheduler.unreported, 2);
        assert!(!scheduler.may_hold_frames());

        scheduler.on_have_output();
        assert_eq!(scheduler.unreported, 1);
        assert!(scheduler.may_hold_frames());

        // A format change uses up the event but not the frame.
        scheduler.on_stream_change();
        assert_eq!(scheduler.unreported, 2);
        scheduler.on_have_output();
        scheduler.on_have_output();
        assert_eq!(scheduler.unreported, 0);
        assert!(!scheduler.may_hold_frames());

        // Output that was never matched to its input is not a frame in flight.
        assert_eq!(scheduler.in_flight.len(), 2);
    }

    /// Generous bound for a signal that must arrive; reached only on failure.
    const SIGNAL_LIMIT: Duration = Duration::from_secs(30);

    type EventSender = mpsc::Sender<windows::core::Result<u32>>;

    struct LogOnDrop(mpsc::Sender<&'static str>);
    impl Drop for LogOnDrop {
        fn drop(&mut self) {
            let _ = self.0.send("released");
        }
    }

    struct FakeEncoder {
        scheduler: MftScheduler,
        events: mpsc::Receiver<windows::core::Result<u32>>,
        drain_events: Option<(EventSender, Vec<u32>)>,
        log: LogOnDrop,
    }

    impl AsyncEncoder for FakeEncoder {
        fn scheduler(&mut self) -> &mut MftScheduler {
            &mut self.scheduler
        }
        fn next_event(&mut self, deadline: Instant) -> Option<windows::core::Result<u32>> {
            let _ = self.log.0.send("waiting");
            let remaining = deadline.saturating_duration_since(Instant::now());
            let event = self.events.recv_timeout(remaining).ok()?;
            let _ = self.log.0.send("event");
            Some(event)
        }
        fn take_output(
            &mut self,
        ) -> Result<Option<crate::encode_windows::EncodedFrame>, EncodeError> {
            self.scheduler.has_output -= 1;
            Ok(None)
        }
        fn drain(&mut self) {
            let _ = self.log.0.send("drain");
            if let Some((events, types)) = self.drain_events.take() {
                for event_type in types {
                    events.send(Ok(event_type)).unwrap();
                }
            }
        }
        fn adopt(&mut self) -> Result<(), EncodeError> {
            let _ = self.log.0.send("adopted");
            Ok(())
        }
        fn shut_down(self) {
            let _ = self.log.0.send("shut down");
        }
    }

    fn fake_encoder(frames: usize) -> (FakeEncoder, EventSender, mpsc::Receiver<&'static str>) {
        let (event_tx, events) = mpsc::channel();
        let (log_tx, log) = mpsc::channel();
        let mut scheduler = MftScheduler::new(166_666);
        let now = Instant::now();
        for _ in 0..frames {
            let time = scheduler.next_sample_time();
            scheduler.register_input(time, now, now);
        }
        let encoder = FakeEncoder {
            scheduler,
            events,
            drain_events: None,
            log: LogOnDrop(log_tx),
        };
        (encoder, event_tx, log)
    }

    const HAVE_OUTPUT: u32 = METransformHaveOutput.0 as u32;
    const DRAIN_COMPLETE: u32 = METransformDrainComplete.0 as u32;

    #[test]
    fn teardown_releases_the_encoder_only_after_its_last_frame() {
        static PARKED: AtomicUsize = AtomicUsize::new(0);
        let (encoder, events, log) = fake_encoder(2);
        let teardown = std::thread::spawn(move || {
            tear_down(
                encoder,
                Instant::now() + SIGNAL_LIMIT,
                Duration::ZERO,
                &PARKED,
            )
            .is_none()
        });
        for _ in 0..2 {
            assert_eq!(log.recv_timeout(SIGNAL_LIMIT), Ok("waiting"));
            events.send(Ok(HAVE_OUTPUT)).unwrap();
            assert_eq!(log.recv_timeout(SIGNAL_LIMIT), Ok("event"));
        }
        assert!(teardown.join().unwrap());
        assert_eq!(log.iter().collect::<Vec<_>>(), ["shut down", "released"]);
        assert_eq!(PARKED.load(Ordering::Acquire), 0);
    }

    #[test]
    fn teardown_without_frames_in_flight_does_not_wait() {
        static PARKED: AtomicUsize = AtomicUsize::new(0);
        let (encoder, _events, log) = fake_encoder(0);
        assert!(tear_down(encoder, Instant::now(), Duration::ZERO, &PARKED).is_none());
        assert_eq!(log.iter().collect::<Vec<_>>(), ["shut down", "released"]);
    }

    #[test]
    fn teardown_keeps_waiting_after_an_encoder_failure() {
        static PARKED: AtomicUsize = AtomicUsize::new(0);
        let (encoder, events, log) = fake_encoder(1);
        let failure = windows::core::Error::from_hresult(windows::Win32::Foundation::E_FAIL);
        events.send(Err(failure)).unwrap();
        events.send(Ok(HAVE_OUTPUT)).unwrap();
        let deadline = Instant::now() + SIGNAL_LIMIT;
        assert!(tear_down(encoder, deadline, Duration::ZERO, &PARKED).is_none());
        assert_eq!(
            log.iter().collect::<Vec<_>>(),
            [
                "waiting",
                "event",
                "waiting",
                "event",
                "shut down",
                "released"
            ]
        );
    }

    #[test]
    fn a_late_frame_releases_the_parked_encoder() {
        static PARKED: AtomicUsize = AtomicUsize::new(0);
        let (encoder, events, log) = fake_encoder(1);
        let parked = tear_down(encoder, Instant::now(), SIGNAL_LIMIT, &PARKED)
            .expect("a busy encoder must be parked");
        for expected in ["waiting", "adopted", "waiting"] {
            assert_eq!(log.recv_timeout(SIGNAL_LIMIT), Ok(expected));
        }
        assert_eq!(PARKED.load(Ordering::Acquire), 1);

        events.send(Ok(HAVE_OUTPUT)).unwrap();
        parked.join().unwrap();
        assert_eq!(
            log.iter().collect::<Vec<_>>(),
            ["event", "shut down", "released"]
        );
        assert_eq!(PARKED.load(Ordering::Acquire), 0);
    }

    #[test]
    fn an_encoder_that_never_finishes_is_kept_and_counted() {
        static PARKED: AtomicUsize = AtomicUsize::new(0);
        let (encoder, _events, log) = fake_encoder(1);
        let parked = tear_down(encoder, Instant::now(), Duration::ZERO, &PARKED)
            .expect("a busy encoder must be parked");
        parked.join().unwrap();
        assert_eq!(
            log.try_iter().collect::<Vec<_>>(),
            ["waiting", "adopted", "waiting", "drain", "waiting"]
        );
        assert_eq!(PARKED.load(Ordering::Acquire), 1);
    }

    #[test]
    fn a_parked_encoder_must_finish_its_drain_too() {
        for (reported, released) in [
            (vec![HAVE_OUTPUT, DRAIN_COMPLETE], true),
            (vec![HAVE_OUTPUT], false),
            (vec![DRAIN_COMPLETE], false),
        ] {
            static PARKED: AtomicUsize = AtomicUsize::new(0);
            PARKED.store(0, Ordering::Release);
            let (mut encoder, events, log) = fake_encoder(1);
            encoder.drain_events = Some((events, reported.clone()));
            let parked = tear_down(encoder, Instant::now(), Duration::ZERO, &PARKED)
                .expect("a busy encoder must be parked");
            parked.join().unwrap();
            let log: Vec<_> = log.try_iter().collect();
            assert_eq!(
                log.ends_with(&["shut down", "released"]),
                released,
                "{log:?}"
            );
            assert_eq!(PARKED.load(Ordering::Acquire), usize::from(!released));
        }
    }

    /// NV12 textures on the first NVIDIA adapter, as the capture pool makes them.
    fn nvidia_frames(width: u32, height: u32) -> (ID3D11Device, LUID, Vec<GpuFrame>) {
        use windows::Win32::Foundation::HMODULE;
        use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_UNKNOWN;
        use windows::Win32::Graphics::Direct3D11::{
            D3D11CreateDevice, ID3D11Multithread, D3D11_BIND_RENDER_TARGET,
            D3D11_BIND_VIDEO_ENCODER, D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_SDK_VERSION,
            D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
        };
        use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_NV12, DXGI_SAMPLE_DESC};
        use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIFactory1};

        // SAFETY: plain DXGI and D3D11 creation calls with valid out pointers.
        unsafe {
            let factory: IDXGIFactory1 = CreateDXGIFactory1().unwrap();
            let (adapter, luid) = (0..)
                .map_while(|index| factory.EnumAdapters1(index).ok())
                .find_map(|adapter| {
                    let desc = adapter.GetDesc1().unwrap();
                    (desc.VendorId == 0x10de).then_some((adapter, desc.AdapterLuid))
                })
                .expect("this test needs an NVIDIA GPU");
            let mut device = None;
            D3D11CreateDevice(
                &adapter,
                D3D_DRIVER_TYPE_UNKNOWN,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                None,
            )
            .unwrap();
            let device: ID3D11Device = device.unwrap();
            let multithread: ID3D11Multithread = device.cast().unwrap();
            let _ = multithread.SetMultithreadProtected(true);
            let desc = D3D11_TEXTURE2D_DESC {
                Width: width,
                Height: height,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_NV12,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_VIDEO_ENCODER.0) as u32,
                CPUAccessFlags: 0,
                MiscFlags: 0,
            };
            let frames = (0..4)
                .map(|capture_id| {
                    let mut texture = None;
                    device
                        .CreateTexture2D(&desc, None, Some(&mut texture))
                        .unwrap();
                    GpuFrame {
                        texture: Arc::new(texture.unwrap()),
                        captured_at: Instant::now(),
                        capture_id,
                    }
                })
                .collect();
            (device, luid, frames)
        }
    }

    /// Before the teardown waited for frames in flight, this crashed the process or
    /// took 5 s in roughly 2% of cycles. Run from the repository root with the
    /// FFmpeg SDK `bin` directory first on PATH:
    /// `cargo test --manifest-path crates/ferryx-rd/Cargo.toml -p ferryx-rd-host --lib -- --ignored --exact --nocapture session::media_gpu_windows::encode_windows_hw::tests::nvidia_teardown_stress`
    #[test]
    #[ignore = "needs an NVIDIA GPU"]
    fn nvidia_teardown_stress() {
        const CYCLES: u32 = 500;
        let (width, height) = (2560, 1440);
        let (device, luid, frames) = nvidia_frames(width, height);
        let mut slowest = Duration::ZERO;
        let mut busy_drops = 0;
        for cycle in 0..CYCLES {
            let owner = std::thread::current();
            let mut encoder = HwMftEncoder::new_with_notifier(
                &device,
                luid,
                EncoderConfig {
                    width,
                    height,
                    bitrate: 20_000_000,
                    fps: 60,
                    keyframe_interval: 0,
                    preferred_codec: VideoCodec::Hevc,
                },
                Arc::new(move || owner.unpark()),
            )
            .unwrap();
            // Odd cycles submit at 60 fps, even ones as fast as the driver accepts.
            let pace = Duration::from_micros(if cycle % 2 == 1 { 16_667 } else { 0 });
            // Sweeps the drop over the first 50 ms in steps that never line up with a frame.
            let drop_at = Instant::now() + Duration::from_micros(u64::from(cycle * 7_919 % 50_000));
            let mut next_submit = Instant::now();
            let mut submitted = 0;
            // At least one frame, however early the drop falls.
            while submitted == 0 || Instant::now() < drop_at {
                encoder.pump_events().unwrap();
                let now = Instant::now();
                match encoder.scheduler.decide(now >= next_submit) {
                    SchedulerAction::ProcessOutput => {
                        encoder.take_output().unwrap();
                    }
                    SchedulerAction::SubmitInput => {
                        encoder
                            .submit_frame(&frames[submitted % frames.len()], now)
                            .unwrap();
                        submitted += 1;
                        next_submit = now + pace;
                    }
                    SchedulerAction::Wait | SchedulerAction::Drained => {
                        // The driver's next event ends this early.
                        let wake = if submitted == 0 {
                            now + SIGNAL_LIMIT
                        } else if next_submit > now {
                            next_submit.min(drop_at)
                        } else {
                            drop_at
                        };
                        std::thread::park_timeout(wake.saturating_duration_since(now));
                    }
                }
            }
            encoder.pump_events().unwrap();
            busy_drops += u32::from(encoder.scheduler.unreported > 0);
            let started = Instant::now();
            drop(encoder);
            let took = started.elapsed();
            slowest = slowest.max(took);
            println!("cycle {cycle}: {submitted} frames, teardown {took:?}");
        }
        println!(
            "{busy_drops} of {CYCLES} drops had frames in flight; slowest teardown {slowest:?}"
        );
        assert!(busy_drops > 0, "no drop hit a frame in flight");
        assert_eq!(PARKED.load(Ordering::Acquire), 0, "encoders were parked");
        assert!(
            slowest < Duration::from_secs(1),
            "slowest teardown {slowest:?}"
        );
    }
}
