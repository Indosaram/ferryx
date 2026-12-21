//! The host's virtual microphone: the input device ("Ferryx Microphone") that
//! host programs record from while a guest talks.
//!
//! The host mixer writes one 10 ms block of 48 kHz mono `f32` at a time. Each
//! OS has its own sink; any other target gets [`UnsupportedSink`], so callers
//! never need a `cfg` of their own.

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
