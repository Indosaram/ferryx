//! Linux: no reliable public signal for "the screen is being recorded now".
//!
//! Under Wayland, screencasts go through the xdg-desktop-portal, whose sessions belong to the
//! requesting app and are not visible to others; under X11 any client can read the screen with
//! no trace. Reporting anything but `Unknown` would be a guess.

use super::CaptureState;

pub(super) fn capture_state() -> CaptureState {
    CaptureState::Unknown
}
