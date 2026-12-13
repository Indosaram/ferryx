//! Windows: no reliable public signal for "the screen is being recorded now".
//!
//! `SetWindowDisplayAffinity(WDA_EXCLUDEFROMCAPTURE)` lets a window opt out of capture but
//! reports nothing about whether a capture is running, and Graphics Capture sessions of other
//! processes are not enumerable. Reporting anything but `Unknown` would be a guess.

use super::CaptureState;

pub(super) fn capture_state() -> CaptureState {
    CaptureState::Unknown
}
