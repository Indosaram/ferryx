//! On-demand macOS virtual display via CoreGraphics `CGVirtualDisplay`.
//!
//! When a MacBook is closed in clamshell mode without an external monitor (or a
//! Mac mini / Mac Studio runs headless without a dummy plug), macOS leaves zero
//! active displays so `SCShareableContent` returns an empty display list even
//! inside a live Aqua session. Creating a `CGVirtualDisplay` for the duration
//! of the capture session gives ScreenCaptureKit and CoreGraphics input
//! injection a real GPU-backed display surface, and releasing the last
//! [`VirtualDisplayLease`] removes the virtual monitor automatically.
//!
//! A weak process-wide slot lets overlapping capture restarts (e.g. topology
//! refreshes, scale changes, audio stand-in streams, or concurrent viewers)
//! retain the same underlying `CGVirtualDisplay` so dropping the replaced
//! capture never tears down the display that its replacement just attached to.
//!
//! The private Objective-C classes are looked up dynamically via
//! `AnyClass::get`, so if Apple removes or restricts them in a future OS
//! release this module degrades cleanly to `None` without panicking.

/// Environment variable that disables on-demand virtual display creation.
pub const DISABLE_VIRTUAL_DISPLAY_ENV: &str = "FERRYX_RD_DISABLE_VIRTUAL_DISPLAY";

pub const DEFAULT_VIRTUAL_WIDTH: u32 = 1920;
pub const DEFAULT_VIRTUAL_HEIGHT: u32 = 1080;
pub const DEFAULT_VIRTUAL_REFRESH_HZ: f64 = 60.0;

const MIN_VIRTUAL_DIM: u32 = 640;
const MAX_VIRTUAL_WIDTH: u32 = 3840;
const MAX_VIRTUAL_HEIGHT: u32 = 2160;

/// Normalizes a requested capture geometry into a safe even-sized virtual
/// display resolution.
pub fn normalize_virtual_dimensions(width: u32, height: u32) -> (u32, u32) {
    let w = if width == 0 {
        DEFAULT_VIRTUAL_WIDTH
    } else {
        width.clamp(MIN_VIRTUAL_DIM, MAX_VIRTUAL_WIDTH) & !1
    };
    let h = if height == 0 {
        DEFAULT_VIRTUAL_HEIGHT
    } else {
        height.clamp(MIN_VIRTUAL_DIM, MAX_VIRTUAL_HEIGHT) & !1
    };
    (w.max(MIN_VIRTUAL_DIM), h.max(MIN_VIRTUAL_DIM))
}

/// Whether `FERRYX_RD_DISABLE_VIRTUAL_DISPLAY` opts out of virtual display creation.
pub fn virtual_display_disabled_from(value: Option<&str>) -> bool {
    value.is_some_and(|raw| {
        let trimmed = raw.trim();
        trimmed == "1"
            || trimmed.eq_ignore_ascii_case("true")
            || trimmed.eq_ignore_ascii_case("yes")
    })
}

pub fn virtual_display_enabled() -> bool {
    !virtual_display_disabled_from(std::env::var(DISABLE_VIRTUAL_DISPLAY_ENV).ok().as_deref())
}

#[cfg(target_os = "macos")]
mod macos {
    use super::*;
    use objc2::encode::{Encode, Encoding, RefEncode};
    use objc2::rc::{Allocated, Retained};
    use objc2::runtime::{AnyClass, AnyObject, Bool};
    use objc2::{class, msg_send};
    use objc2_foundation::NSString;
    use std::sync::{Arc, Mutex, Weak};

    /// ABI-exact `CGSize` (`{CGSize=dd}`) for `CGVirtualDisplayDescriptor`.
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct ObjcCGSize {
        width: f64,
        height: f64,
    }

    unsafe impl Encode for ObjcCGSize {
        const ENCODING: Encoding = Encoding::Struct("CGSize", &[f64::ENCODING, f64::ENCODING]);
    }

    unsafe impl RefEncode for ObjcCGSize {
        const ENCODING_REF: Encoding = Encoding::Pointer(&Self::ENCODING);
    }

    /// ABI-exact `CGPoint` (`{CGPoint=dd}`) for CIE 1931 display primaries.
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct ObjcCGPoint {
        x: f64,
        y: f64,
    }

    unsafe impl Encode for ObjcCGPoint {
        const ENCODING: Encoding = Encoding::Struct("CGPoint", &[f64::ENCODING, f64::ENCODING]);
    }

    unsafe impl RefEncode for ObjcCGPoint {
        const ENCODING_REF: Encoding = Encoding::Pointer(&Self::ENCODING);
    }

    /// Owns a live CoreGraphics `CGVirtualDisplay`. Dropping the last `Arc`
    /// releases the underlying Objective-C instance, removing the virtual
    /// display from macOS.
    pub struct VirtualDisplay {
        display_id: u32,
        width: u32,
        height: u32,
        _display: Retained<AnyObject>,
        _queue: dispatch2::DispatchRetained<dispatch2::DispatchQueue>,
    }

    // SAFETY: `CGVirtualDisplay` and its serial `DispatchQueue` are thread-safe
    // CoreGraphics/GCD objects; the handle is immutable after creation and only
    // released when the last `Arc<VirtualDisplay>` drops.
    unsafe impl Send for VirtualDisplay {}
    unsafe impl Sync for VirtualDisplay {}

    /// Shared reference keeping the active on-demand virtual display alive.
    pub type VirtualDisplayLease = Arc<VirtualDisplay>;

    static ACTIVE_VIRTUAL_DISPLAY: Mutex<Weak<VirtualDisplay>> = Mutex::new(Weak::new());

    /// Whether the macOS runtime exposes the `CGVirtualDisplay` class family
    /// and virtual displays have not been disabled by environment configuration.
    pub fn is_available() -> bool {
        if !virtual_display_enabled() {
            return false;
        }
        AnyClass::get(c"CGVirtualDisplay").is_some()
            && AnyClass::get(c"CGVirtualDisplayDescriptor").is_some()
            && AnyClass::get(c"CGVirtualDisplayMode").is_some()
            && AnyClass::get(c"CGVirtualDisplaySettings").is_some()
    }

    impl VirtualDisplay {
        /// Retains the active on-demand virtual display when `display_id`
        /// refers to it, so a replacement capture keeps it alive after the
        /// previous capture drops.
        pub fn retain_if_matching(display_id: u32) -> Option<VirtualDisplayLease> {
            let slot = ACTIVE_VIRTUAL_DISPLAY
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            slot.upgrade()
                .filter(|display| display.display_id == display_id)
        }

        /// Returns the existing active on-demand virtual display if one is
        /// already alive, or creates a new one for headless/clamshell capture.
        pub fn acquire(width: u32, height: u32, refresh_hz: f64) -> Option<VirtualDisplayLease> {
            let mut slot = ACTIVE_VIRTUAL_DISPLAY
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(existing) = slot.upgrade() {
                return Some(existing);
            }
            let created = Arc::new(Self::create_raw(width, height, refresh_hz)?);
            *slot = Arc::downgrade(&created);
            Some(created)
        }

        /// Creates a fresh `CGVirtualDisplay` with normalized dimensions and
        /// applies its mode list. Returns `None` when disabled, unsupported by
        /// the OS, or rejected by WindowServer.
        fn create_raw(width: u32, height: u32, refresh_hz: f64) -> Option<Self> {
            if !virtual_display_enabled() {
                return None;
            }
            let (width, height) = normalize_virtual_dimensions(width, height);
            let refresh = if refresh_hz.is_finite() && refresh_hz >= 24.0 {
                refresh_hz.clamp(24.0, 120.0)
            } else {
                DEFAULT_VIRTUAL_REFRESH_HZ
            };

            let display_cls = AnyClass::get(c"CGVirtualDisplay")?;
            let descriptor_cls = AnyClass::get(c"CGVirtualDisplayDescriptor")?;
            let mode_cls = AnyClass::get(c"CGVirtualDisplayMode")?;
            let settings_cls = AnyClass::get(c"CGVirtualDisplaySettings")?;

            objc2::rc::autoreleasepool(|_| unsafe {
                let queue = dispatch2::DispatchQueue::new("ferryx-rd-host.virtual-display", None);

                let descriptor: Option<Retained<AnyObject>> = msg_send![descriptor_cls, new];
                let descriptor = descriptor?;

                let name = NSString::from_str("Ferryx Virtual Display");
                let _: () = msg_send![&*descriptor, setName: &*name];
                let _: () = msg_send![&*descriptor, setMaxPixelsWide: width];
                let _: () = msg_send![&*descriptor, setMaxPixelsHigh: height];
                // ~96 DPI physical dimensions so macOS picks sane UI scaling.
                let physical = ObjcCGSize {
                    width: f64::from(width) * 25.4 / 96.0,
                    height: f64::from(height) * 25.4 / 96.0,
                };
                let _: () = msg_send![&*descriptor, setSizeInMillimeters: physical];
                let _: () = msg_send![&*descriptor, setVendorID: 0xF329u32];
                let _: () = msg_send![&*descriptor, setProductID: 0x0001u32];
                let _: () = msg_send![&*descriptor, setSerialNum: 0x0001u32];
                // Standard sRGB / Rec.709 CIE 1931 chromaticity coordinates.
                let _: () =
                    msg_send![&*descriptor, setRedPrimary: ObjcCGPoint { x: 0.64, y: 0.33 }];
                let _: () =
                    msg_send![&*descriptor, setGreenPrimary: ObjcCGPoint { x: 0.30, y: 0.60 }];
                let _: () =
                    msg_send![&*descriptor, setBluePrimary: ObjcCGPoint { x: 0.15, y: 0.06 }];
                let _: () =
                    msg_send![&*descriptor, setWhitePoint: ObjcCGPoint { x: 0.3127, y: 0.3290 }];
                let queue_ptr = std::ptr::from_ref(&*queue).cast::<AnyObject>();
                let _: () = msg_send![&*descriptor, setQueue: queue_ptr];

                let display_alloc: Allocated<AnyObject> = msg_send![display_cls, alloc];
                let display: Option<Retained<AnyObject>> =
                    msg_send![display_alloc, initWithDescriptor: &*descriptor];
                let display = display?;

                let mode_alloc: Allocated<AnyObject> = msg_send![mode_cls, alloc];
                let mode: Option<Retained<AnyObject>> = msg_send![
                    mode_alloc,
                    initWithWidth: width,
                    height: height,
                    refreshRate: refresh
                ];
                let mode = mode?;

                let modes: Retained<AnyObject> =
                    msg_send![class!(NSArray), arrayWithObject: &*mode];

                let settings: Option<Retained<AnyObject>> = msg_send![settings_cls, new];
                let settings = settings?;
                // 1x pixel-exact mode so logical and pixel dimensions match the request.
                let _: () = msg_send![&*settings, setHiDPI: 0u32];
                let _: () = msg_send![&*settings, setModes: &*modes];

                let applied: Bool = msg_send![&*display, applySettings: &*settings];
                let display_id: u32 = msg_send![&*display, displayID];
                if !applied.as_bool() || display_id == 0 {
                    tracing::warn!(
                        applied = applied.as_bool(),
                        display_id,
                        width,
                        height,
                        "CGVirtualDisplay failed to apply settings or returned displayID 0"
                    );
                    return None;
                }

                tracing::info!(
                    display_id,
                    width,
                    height,
                    refresh,
                    "created on-demand macOS CGVirtualDisplay for headless/clamshell capture"
                );
                Some(Self {
                    display_id,
                    width,
                    height,
                    _display: display,
                    _queue: queue,
                })
            })
        }

        pub fn display_id(&self) -> u32 {
            self.display_id
        }

        pub fn dimensions(&self) -> (u32, u32) {
            (self.width, self.height)
        }
    }

    impl Drop for VirtualDisplay {
        fn drop(&mut self) {
            tracing::info!(
                display_id = self.display_id,
                width = self.width,
                height = self.height,
                "releasing on-demand macOS CGVirtualDisplay"
            );
        }
    }
}

#[cfg(target_os = "macos")]
pub use macos::{is_available, VirtualDisplay, VirtualDisplayLease};

#[cfg(not(target_os = "macos"))]
pub fn is_available() -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_virtual_dimensions_clamps_and_rounds_to_even() {
        assert_eq!(
            normalize_virtual_dimensions(0, 0),
            (DEFAULT_VIRTUAL_WIDTH, DEFAULT_VIRTUAL_HEIGHT)
        );
        assert_eq!(normalize_virtual_dimensions(1921, 1081), (1920, 1080));
        assert_eq!(normalize_virtual_dimensions(100, 100), (640, 640));
        assert_eq!(normalize_virtual_dimensions(8000, 5000), (3840, 2160));
    }

    #[test]
    fn virtual_display_env_opt_out_parses_truthy_values() {
        assert!(!virtual_display_disabled_from(None));
        assert!(!virtual_display_disabled_from(Some("0")));
        assert!(!virtual_display_disabled_from(Some("false")));
        assert!(virtual_display_disabled_from(Some("1")));
        assert!(virtual_display_disabled_from(Some("true")));
        assert!(virtual_display_disabled_from(Some("YES")));
    }
}
