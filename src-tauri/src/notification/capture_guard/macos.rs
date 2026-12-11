//! macOS: no reliable public signal for "the screen is being recorded now".
//!
//! `CGPreflightScreenCaptureAccess` only says whether *this* app holds the Screen Recording
//! permission, not whether anything is recording, and other apps' capture sessions are not
//! observable through a public API. Reporting anything but `Unknown` would be a guess.

use super::CaptureState;

pub(super) fn capture_state() -> CaptureState {
    CaptureState::Unknown
}
