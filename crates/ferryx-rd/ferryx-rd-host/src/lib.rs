#[cfg(target_os = "linux")]
pub mod audio_linux;
pub mod audio_opus;
#[cfg(any(target_os = "macos", test))]
mod audio_stall;
#[cfg(target_os = "windows")]
pub mod audio_windows;
pub(crate) mod buffer_pool;
#[cfg(target_os = "linux")]
pub mod capture_linux;
#[cfg(target_os = "linux")]
pub mod capture_linux_portal;
#[cfg(target_os = "linux")]
pub mod capture_linux_x11;
#[cfg(target_os = "macos")]
pub mod capture_macos;
#[cfg(target_os = "windows")]
pub mod capture_windows;
#[cfg(any(target_os = "linux", target_os = "windows", target_os = "macos"))]
mod clipboard_image;
#[cfg(target_os = "linux")]
pub mod clipboard_linux;
#[cfg(target_os = "macos")]
pub mod clipboard_macos;
#[cfg(target_os = "windows")]
pub mod clipboard_windows;
#[cfg(any(target_os = "linux", target_os = "windows", target_os = "macos"))]
mod cursor;
pub mod display_mode;
#[cfg(target_os = "linux")]
pub mod encode_linux;
#[cfg(target_os = "macos")]
pub mod encode_vt;
#[cfg(target_os = "windows")]
pub mod encode_windows;
#[cfg(target_os = "linux")]
mod gamepad_linux;
#[cfg(target_os = "windows")]
mod gamepad_windows;
pub mod guests;
mod idr;
#[cfg(target_os = "linux")]
pub mod inject_linux;
#[cfg(target_os = "macos")]
pub mod inject_macos;
#[cfg(target_os = "windows")]
pub mod inject_windows;
#[cfg(any(target_os = "windows", test))]
mod mf_encoder_policy;
pub mod mic_hub;
#[cfg(any(target_os = "windows", test))]
mod mmcss;
/// Command-line front end of the host, run as `ferryx rd-host`.
#[cfg(feature = "cli")]
pub mod standalone;
// Shared side-aware modifier key tracker used by macOS, Windows, and Linux injectors.
#[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux", test))]
mod modifier_keys;
#[cfg(feature = "maho-relay")]
pub mod relay;
#[cfg(target_os = "windows")]
pub mod service_windows;
pub mod session;
mod sleep_inhibit;
#[cfg(any(target_os = "macos", test))]
pub mod virtual_display_macos;
pub mod virtual_mic;
pub mod virtual_mic_default;
#[cfg(target_os = "linux")]
pub mod virtual_mic_linux;
#[cfg(target_os = "macos")]
pub mod virtual_mic_macos;
// The driver contract and its tests build everywhere; SetupAPI and the IOCTL
// client inside are Windows-only.
#[cfg(any(target_os = "windows", test))]
pub mod virtual_mic_windows;
pub mod windows_logic;
pub mod windows_session;
pub mod worker_control;

#[cfg(test)]
#[path = "../../test-support/allocations.rs"]
mod test_alloc;

#[cfg(target_os = "macos")]
pub use capture_macos::{CaptureConfig, CaptureEvent, CaptureFrame, ScreenCapture};
#[cfg(target_os = "windows")]
pub use capture_windows::WindowsCapture;

/// Diagnostic log channel available on every target: on Windows it appends to
/// the service log (which the worker also opens), elsewhere it goes to tracing.
#[cfg(target_os = "windows")]
pub fn host_log(message: &str) {
    service_windows::service_log(message);
}
#[cfg(not(target_os = "windows"))]
pub fn host_log(message: &str) {
    tracing::info!(target: "ferryx_rd_host", "{message}");
}

/// Current process-lifetime accept and TLS-success counts from the inline
/// accept loop. The session worker's watchdog feeds these to
/// [`windows_session::worker_should_recycle`].
pub fn worker_stream_counters() -> (u32, u32) {
    use std::sync::atomic::Ordering;
    (
        session::SERVER_ACCEPTS.load(Ordering::Relaxed),
        session::SERVER_TLS_SUCCESSES.load(Ordering::Relaxed),
    )
}

/// Returns the process-lifetime accept loop iteration count from the host server.
pub fn server_loop_iterations() -> u64 {
    session::SERVER_LOOP_ITERATIONS.load(std::sync::atomic::Ordering::Relaxed)
}
#[cfg(target_os = "windows")]
pub use clipboard_windows::WindowsClipboard;
#[cfg(target_os = "macos")]
pub use encode_vt::{EncodedFrame, EncoderConfig, VideoToolboxEncoder};
#[cfg(target_os = "windows")]
pub use encode_windows::MediaFoundationEncoder;
#[cfg(target_os = "macos")]
pub use inject_macos::{accessibility_is_trusted, request_accessibility, InputInjector};
#[cfg(target_os = "windows")]
pub use inject_windows::WindowsInputInjector;

/// Builds the Windows host configuration, waiting up to `limit` for DXGI to
/// describe an output instead of failing at once.
///
/// A worker spawned onto the secure desktop starts before any output can be
/// enumerated. Returning an error there would exit the process and the service
/// would respawn it immediately, so the worker waits for the startup budget
/// ([`windows_session::WORKER_OUTPUT_STARTUP_LIMIT`]). An embedded host calls
/// this only while serving a request and passes that request's budget. Each
/// probe creates a D3D11 device, so the retries back off
/// ([`windows_session::output_wait_backoff`]).
#[cfg(target_os = "windows")]
pub fn windows_default_blocking(
    bootstrap_pin: Option<String>,
    pairing_store: session::PairingStore,
    limit: std::time::Duration,
) -> Result<session::HostConfig, session::SessionError> {
    let started = std::time::Instant::now();
    let mut attempt = 0_u32;
    loop {
        match session::HostConfig::windows_default(bootstrap_pin.clone(), pairing_store.clone()) {
            Ok(config) => return Ok(config),
            Err(error) => {
                if !windows_session::keep_waiting_for_output(started.elapsed(), limit) {
                    return Err(error);
                }
                tracing::debug!(%error, "waiting for a capturable output");
                std::thread::sleep(windows_session::output_wait_backoff(attempt));
                attempt = attempt.saturating_add(1);
            }
        }
    }
}
#[cfg(target_os = "linux")]
pub use session::{
    focused_output_name, probe_hyprland_monitors, reprobe_output_if_missing, resolve_output_target,
};
pub use session::{
    random_pin, select_focused_output, ConsentPrompt, DisplayInfo, HostConfig, HostServer,
    PairingRecord, PairingStore, SessionState, TimestampStats, VideoFrame,
};
