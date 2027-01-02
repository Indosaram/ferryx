//! WASAPI loopback capture producing the protocol wire audio format
//! (interleaved f32 LE stereo at 48 kHz, matching `ferryx-rd-render::audio`).
//!
//! The capture taps the default render endpoint in shared mode, so whatever
//! the Windows desktop plays (apps, browsers, system sounds) is what streams
//! to the client. Shared-mode loopback wakes the worker through a WASAPI
//! event rather than polling the endpoint.

#[cfg(target_os = "windows")]
mod imp {
    use crate::windows_logic::{convert_to_wire_audio, SourceAudioFormat};
    use windows::core::GUID;
    use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_FAILED};
    use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};

    struct CaptureEvent(HANDLE);
    impl Drop for CaptureEvent {
        fn drop(&mut self) {
            // SAFETY: this guard uniquely owns the event handle.
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
    use std::time::{Duration, Instant};
    use windows::Win32::Media::Audio::{
        eMultimedia, eRender, IAudioCaptureClient, IAudioClient, IMMDeviceEnumerator,
        MMDeviceEnumerator, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
        AUDCLNT_STREAMFLAGS_LOOPBACK, WAVEFORMATEX, WAVEFORMATEXTENSIBLE,
    };
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_ALL,
        COINIT_MULTITHREADED,
    };

    /// RAII guard balancing `CoInitializeEx` with `CoUninitialize` only when this call
    /// initialized the apartment (`S_OK` or `S_FALSE`).
    struct ComGuard(bool);
    impl ComGuard {
        fn init_mta() -> Self {
            // SAFETY: initializing COM MTA for the current worker thread.
            let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
            // S_OK (0) or S_FALSE (1) both increment the thread COM init refcount.
            Self(hr.0 == 0 || hr.0 == 1)
        }
    }
    impl Drop for ComGuard {
        fn drop(&mut self) {
            if self.0 {
                // SAFETY: matches a successful `CoInitializeEx` on this thread.
                unsafe { CoUninitialize() };
            }
        }
    }

    /// KSDATAFORMAT_SUBTYPE_IEEE_FLOAT.
    const IEEE_FLOAT_SUBFORMAT: GUID = GUID::from_u128(0x0000_0003_0000_0010_8000_00aa_0038_9b71);
    const WAVE_FORMAT_IEEE_FLOAT: u16 = 3;
    const WAVE_FORMAT_EXTENSIBLE: u16 = 0xFFFE;
    const WAVE_FORMAT_PCM: u16 = 1;
    const AUDCLNT_BUFFERFLAGS_SILENT: u32 = 0x2;
    const AUDCLNT_E_DEVICE_INVALIDATED: windows::core::HRESULT =
        windows::core::HRESULT(0x8889_0004_u32 as i32);
    const AUDCLNT_E_SERVICE_NOT_RUNNING: windows::core::HRESULT =
        windows::core::HRESULT(0x8889_0010_u32 as i32);
    const INITIAL_REOPEN_BACKOFF: Duration = Duration::from_millis(250);
    const MAX_REOPEN_BACKOFF: Duration = Duration::from_secs(5);

    fn is_endpoint_invalidated(error: &windows::core::Error) -> bool {
        matches!(
            error.code(),
            AUDCLNT_E_DEVICE_INVALIDATED | AUDCLNT_E_SERVICE_NOT_RUNNING
        )
    }

    struct ActiveCapture {
        audio_client: IAudioClient,
        capture_client: IAudioCaptureClient,
        source: SourceAudioFormat,
        event: CaptureEvent,
    }

    impl Drop for ActiveCapture {
        fn drop(&mut self) {
            unsafe {
                let _ = self.audio_client.Stop();
            }
        }
    }

    pub struct WindowsAudioCapture {
        // Declared before `_com` so COM interfaces drop before `CoUninitialize`.
        active: Option<ActiveCapture>,
        next_retry_at: Option<Instant>,
        retry_backoff: Duration,
        logged_reopen_error: bool,
        _com: ComGuard,
    }

    // SAFETY: COM interface pointers; used from the owning worker thread only.
    unsafe impl Send for WindowsAudioCapture {}

    impl WindowsAudioCapture {
        fn open_active() -> Result<ActiveCapture, String> {
            unsafe {
                let enumerator: IMMDeviceEnumerator =
                    CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
                        .map_err(|error| format!("MMDeviceEnumerator: {error}"))?;
                let device = enumerator
                    .GetDefaultAudioEndpoint(eRender, eMultimedia)
                    .map_err(|error| format!("default render endpoint: {error}"))?;
                let audio_client: IAudioClient = device
                    .Activate(CLSCTX_ALL, None)
                    .map_err(|error| format!("IAudioClient activate: {error}"))?;
                let format_ptr: *mut WAVEFORMATEX = audio_client
                    .GetMixFormat()
                    .map_err(|error| format!("GetMixFormat: {error}"))?;
                if format_ptr.is_null() {
                    return Err("mix format was null".into());
                }
                let source = match parse_mix_format(format_ptr) {
                    Ok(source) => source,
                    Err(message) => {
                        CoTaskMemFree(Some(format_ptr.cast()));
                        return Err(message);
                    }
                };
                if let Err(error) = audio_client.Initialize(
                    AUDCLNT_SHAREMODE_SHARED,
                    AUDCLNT_STREAMFLAGS_LOOPBACK | AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
                    2_000_000, // 200 ms buffer, drained far faster
                    0,
                    format_ptr,
                    None,
                ) {
                    CoTaskMemFree(Some(format_ptr.cast()));
                    return Err(format!("loopback initialize: {error}"));
                }
                CoTaskMemFree(Some(format_ptr.cast()));
                let capture_client: IAudioCaptureClient = audio_client
                    .GetService()
                    .map_err(|error| format!("IAudioCaptureClient: {error}"))?;
                let event = CaptureEvent(
                    CreateEventW(None, false, false, None)
                        .map_err(|error| format!("audio event: {error}"))?,
                );
                audio_client
                    .SetEventHandle(event.0)
                    .map_err(|error| format!("audio SetEventHandle: {error}"))?;
                audio_client
                    .Start()
                    .map_err(|error| format!("capture start: {error}"))?;
                Ok(ActiveCapture {
                    audio_client,
                    capture_client,
                    source,
                    event,
                })
            }
        }

        /// Initializes loopback capture on the default render endpoint.
        pub fn new() -> Result<Self, String> {
            let com = ComGuard::init_mta();
            let active = Self::open_active()?;
            Ok(Self {
                active: Some(active),
                next_retry_at: None,
                retry_backoff: INITIAL_REOPEN_BACKOFF,
                logged_reopen_error: false,
                _com: com,
            })
        }

        fn try_reopen(&mut self) {
            match Self::open_active() {
                Ok(fresh) => {
                    self.active = Some(fresh);
                    self.next_retry_at = None;
                    self.retry_backoff = INITIAL_REOPEN_BACKOFF;
                    self.logged_reopen_error = false;
                }
                Err(error) => {
                    if !self.logged_reopen_error {
                        tracing::warn!(%error, "failed to reopen WASAPI default render endpoint; backing off");
                        self.logged_reopen_error = true;
                    }
                    self.next_retry_at = Some(Instant::now() + self.retry_backoff);
                    self.retry_backoff = (self.retry_backoff * 2).min(MAX_REOPEN_BACKOFF);
                }
            }
        }

        /// Drains every queued loopback packet, returning wire-format f32 LE
        /// stereo bytes. Empty when the endpoint produced nothing (silence).
        pub fn poll(&mut self) -> Vec<u8> {
            if self.active.is_none() {
                let now = Instant::now();
                if let Some(retry_at) = self.next_retry_at {
                    if now < retry_at {
                        std::thread::sleep((retry_at - now).min(Duration::from_millis(100)));
                        return Vec::new();
                    }
                }
                self.try_reopen();
                if self.active.is_none() {
                    return Vec::new();
                }
            }

            let (converted, invalidated) = {
                let active = self.active.as_ref().expect("active capture");
                // Bounded for cancellation during silence; packet readiness, not a timer,
                // drives normal capture. Existing callers retain the poll API.
                if unsafe { WaitForSingleObject(active.event.0, 100) } == WAIT_FAILED {
                    tracing::warn!("WASAPI readiness wait failed");
                    return Vec::new();
                }
                let mut raw = Vec::new();
                let mut needs_reopen = false;
                loop {
                    let packet_bytes = match unsafe { active.capture_client.GetNextPacketSize() } {
                        Ok(frames) => frames,
                        Err(error) => {
                            if is_endpoint_invalidated(&error) {
                                tracing::info!(%error, "WASAPI default render endpoint invalidated; reopening");
                                needs_reopen = true;
                            } else {
                                tracing::debug!("audio packet size failed: {error}");
                            }
                            break;
                        }
                    };
                    if packet_bytes == 0 {
                        break;
                    }
                    let mut data: *mut u8 = std::ptr::null_mut();
                    let mut frames = 0_u32;
                    let mut flags = 0_u32;
                    if let Err(error) = unsafe {
                        active.capture_client.GetBuffer(
                            &mut data,
                            &mut frames,
                            &mut flags,
                            None,
                            None,
                        )
                    } {
                        if is_endpoint_invalidated(&error) {
                            tracing::info!(%error, "WASAPI endpoint invalidated during GetBuffer; reopening");
                            needs_reopen = true;
                        } else {
                            tracing::debug!("audio GetBuffer failed: {error}");
                        }
                        break;
                    }
                    let frame_bytes =
                        active.source.channels * if active.source.is_float { 4 } else { 2 };
                    if flags & AUDCLNT_BUFFERFLAGS_SILENT != 0 {
                        // Buffer contents are undefined while the flag is set.
                        raw.resize(raw.len() + frames as usize * frame_bytes, 0);
                    } else if !data.is_null() {
                        let slice = unsafe {
                            std::slice::from_raw_parts(data, frames as usize * frame_bytes)
                        };
                        raw.extend_from_slice(slice);
                    }
                    if let Err(error) = unsafe { active.capture_client.ReleaseBuffer(frames) } {
                        if is_endpoint_invalidated(&error) {
                            tracing::info!(%error, "WASAPI endpoint invalidated during ReleaseBuffer; reopening");
                            needs_reopen = true;
                        } else {
                            tracing::debug!("audio ReleaseBuffer failed: {error}");
                        }
                        break;
                    }
                }
                let converted = if raw.is_empty() {
                    Vec::new()
                } else {
                    convert_to_wire_audio(&raw, &active.source)
                };
                (converted, needs_reopen)
            };

            if invalidated {
                // Drop the invalidated endpoint immediately so we never spin against it.
                self.active = None;
                self.try_reopen();
            }
            converted
        }
    }

    fn parse_mix_format(format: *mut WAVEFORMATEX) -> Result<SourceAudioFormat, String> {
        // SAFETY: the mix format pointer is a valid WAVEFORMATEX from WASAPI.
        let header = unsafe { &*format };
        let is_float = match header.wFormatTag {
            WAVE_FORMAT_IEEE_FLOAT => true,
            WAVE_FORMAT_EXTENSIBLE => {
                // Packed layout: never form references to its fields.
                // SAFETY: WASAPI guarantees an extensible tag carries a
                // WAVEFORMATEXTENSIBLE layout.
                let extensible = format.cast::<WAVEFORMATEXTENSIBLE>();
                let sub_format =
                    unsafe { core::ptr::addr_of!((*extensible).SubFormat).read_unaligned() };
                sub_format == IEEE_FLOAT_SUBFORMAT
            }
            WAVE_FORMAT_PCM => false,
            tag => return Err(format!("unsupported mix format tag: {tag:#x}")),
        };
        // `convert_to_wire_audio` assumes 32-bit float or 16-bit int frames;
        // any other width would desynchronize the wire samples.
        let expected_bits = if is_float { 32 } else { 16 };
        // WAVEFORMATEX is packed: copy fields to locals before formatting them.
        let bits_per_sample = header.wBitsPerSample;
        if bits_per_sample != expected_bits {
            return Err(format!(
                "unsupported sample width: {bits_per_sample} bits (expected {expected_bits})"
            ));
        }
        let channels = header.nChannels as usize;
        if channels == 0 {
            return Err("mix format has no channels".into());
        }
        if header.nSamplesPerSec == 0 {
            return Err("mix format has no sample rate".into());
        }
        Ok(SourceAudioFormat {
            channels,
            sample_rate: header.nSamplesPerSec,
            is_float,
        })
    }
}

#[cfg(target_os = "windows")]
pub use imp::WindowsAudioCapture;
