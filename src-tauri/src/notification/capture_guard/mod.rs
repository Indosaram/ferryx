//! Screen-capture and privacy presence for alert suppression.
//!
//! An alert must not appear while the screen it would land on is recorded or mirrored, or while
//! the owner asked for silence. Two honest inputs feed that:
//!
//! - a client-reported `screen_captured` (iOS `UIScreen.isCaptured` on the phone app), and
//! - the owner's cross-platform `privacy_silence` toggle,
//!
//! both carried by the existing `panel-presence` report and applied by the hub
//! `push_policy::arbitrate_alert_surface`.
//!
//! The desktop has no reliable public API that says "the screen is being recorded right now" on
//! macOS, Windows or Linux, so [`desktop_capture_state`] reports [`CaptureState::Unknown`] on every
//! desktop target. It never claims the screen is not recorded: there is deliberately no such
//! state to report.

use serde::{Deserialize, Serialize};

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "windows")]
mod windows;

#[cfg(target_os = "linux")]
use linux as platform;
#[cfg(target_os = "macos")]
use macos as platform;
#[cfg(target_os = "windows")]
use windows as platform;

/// What is known about screen capture. There is no "not recording" value: the absence of a
/// capture signal is `Unknown`, never proof that nothing is recording.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum CaptureState {
    /// A trustworthy source says the screen is captured right now.
    Active,
    /// No trustworthy source either way.
    Unknown,
}

impl CaptureState {
    pub fn as_str(self) -> &'static str {
        match self {
            CaptureState::Active => "active",
            CaptureState::Unknown => "unknown",
        }
    }

    /// A client's `screenCaptured` report: `true` is `Active`; `false` or absent stays `Unknown`.
    pub fn from_client_report(screen_captured: Option<bool>) -> Self {
        if screen_captured == Some(true) {
            CaptureState::Active
        } else {
            CaptureState::Unknown
        }
    }
}

/// This desktop's own capture state. Always `Unknown` on macOS, Windows and Linux (see the
/// platform modules for why each OS offers no reliable signal), and on any other target.
pub fn desktop_capture_state() -> CaptureState {
    #[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
    {
        platform::capture_state()
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
    {
        CaptureState::Unknown
    }
}

/// One device's capture and privacy flags, as its `panel-presence` report carries them.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CaptureGuard {
    /// The device's screen is recorded or mirrored (client-reported).
    #[serde(default)]
    pub screen_captured: bool,
    /// The owner silenced alerts on this device.
    #[serde(default)]
    pub privacy_silence: bool,
}

impl CaptureGuard {
    /// The guard for a device's report: a capture counts only when the client reports it.
    pub fn from_report(screen_captured: Option<bool>, privacy_silence: Option<bool>) -> Self {
        Self {
            screen_captured: CaptureState::from_client_report(screen_captured)
                == CaptureState::Active,
            privacy_silence: privacy_silence.unwrap_or(false),
        }
    }

    /// Whether any alert surface (chip or push) must stay hidden for this device.
    pub fn suppresses_alerts(self) -> bool {
        self.screen_captured || self.privacy_silence
    }

    /// The hub presence flags this guard reports.
    pub fn presence_flags(self) -> ferryx_hub_proto::supervisor::push_policy::PresenceFlags {
        ferryx_hub_proto::supervisor::push_policy::PresenceFlags {
            screen_captured: self.screen_captured,
            privacy_silence: self.privacy_silence,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_desktop_never_claims_the_screen_is_not_recorded() {
        assert_eq!(desktop_capture_state(), CaptureState::Unknown);
        assert_eq!(desktop_capture_state().as_str(), "unknown");
        for state in [CaptureState::Active, CaptureState::Unknown] {
            assert_ne!(state.as_str(), "not_recording");
            let wire = serde_json::to_string(&state).unwrap();
            assert!(!wire.contains("not"), "{wire}");
        }
    }

    #[test]
    fn only_a_positive_client_report_counts_as_capture() {
        assert_eq!(
            CaptureState::from_client_report(Some(true)),
            CaptureState::Active
        );
        assert_eq!(
            CaptureState::from_client_report(Some(false)),
            CaptureState::Unknown
        );
        assert_eq!(
            CaptureState::from_client_report(None),
            CaptureState::Unknown
        );
    }

    #[test]
    fn capture_or_privacy_silence_suppresses_alerts() {
        assert!(!CaptureGuard::from_report(None, None).suppresses_alerts());
        assert!(!CaptureGuard::from_report(Some(false), Some(false)).suppresses_alerts());
        let captured = CaptureGuard::from_report(Some(true), None);
        assert!(captured.suppresses_alerts());
        assert!(captured.presence_flags().screen_captured);
        let silenced = CaptureGuard::from_report(None, Some(true));
        assert!(silenced.suppresses_alerts());
        assert!(silenced.presence_flags().privacy_silence);
        let parsed: CaptureGuard = serde_json::from_str(r#"{"screenCaptured":true}"#).unwrap();
        assert_eq!(
            parsed,
            CaptureGuard {
                screen_captured: true,
                privacy_silence: false
            }
        );
    }
}
