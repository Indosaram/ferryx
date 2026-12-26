//! Session-local codec fallback based on the backend that actually decoded a frame.
//!
//! Implementation lives in `ferryx_rd_app::ipc_codec`.

pub use ferryx_rd_app::ipc_codec::*;

#[cfg(all(
    test,
    any(target_os = "macos", target_os = "windows", target_os = "linux")
))]
mod hw_accel_tests {
    use super::*;
    use ferryx_rd_decode::{CodecKind, HardwareAcceleration};

    #[test]
    fn hardware_hevc_does_not_downgrade_or_consume_the_latch() {
        #[cfg(target_os = "macos")]
        let acceleration = HardwareAcceleration::VideoToolbox;
        #[cfg(target_os = "windows")]
        let acceleration = HardwareAcceleration::D3d11va;
        #[cfg(target_os = "linux")]
        let acceleration = HardwareAcceleration::Vaapi;

        let mut policy = RdCodecPolicy::new(None);
        assert_eq!(
            policy.observe_decoded(CodecKind::Hevc, acceleration),
            CodecAction::Keep
        );
        assert_eq!(
            policy.observe_decoded(CodecKind::Hevc, HardwareAcceleration::Software),
            CodecAction::DowngradeToH264
        );
    }
}
