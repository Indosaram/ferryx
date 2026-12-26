//! Pure notification and attention lifecycle kernel for Ferryx.
//!
//! This crate contains zero I/O, zero OS APIs, and zero wall-clock calls (`Instant::now()` /
//! `SystemTime::now()`). All time-dependent transitions accept an explicit `now_ms: u64` virtual
//! clock so desktop, daemon, and TLA+ trace verification share identical deterministic behavior.

pub mod arbitrator;
pub mod diagnostics;
pub mod kernel;
pub mod model;
pub mod mute;
pub mod presence;
#[cfg(test)]
mod wire_vectors;

pub use arbitrator::{
    arbitrate_mobile_delivery, select_clear_withdrawals, BoundedLru, CaptureGuard,
    DesktopPresenceSummary, MobileDeliveryDecision, MobileDevicePresence, MobilePushPrefs,
    PushKind, SuppressReason,
};
pub use diagnostics::{DiagnosticEvent, NotificationDiagnostics, MAX_DIAGNOSTIC_EVENTS};
pub use kernel::{
    AttentionAction, AttentionInput, AttentionKernel, BannerContent, KernelEffect,
    KernelTraceEvent, BELL_COALESCE_WINDOW_MS, BELL_THROTTLE_MS, DONE_SETTLE_MS,
};
pub use model::{
    sanitize_text, truncate_text, AlertLoudness, AttentionCounts, AttentionItem, AttentionKey,
    AttentionKind, AttentionShelf, AttentionSnapshot, AttentionStatus, ChattyPrompt, FinishedMode,
    LoudnessOverrides, NavigationTarget, NotificationSettings, NotifyError, PromptAction,
    SystemNoticeKind, LONG_TURN_MS, MAX_BODY_LEN, MAX_TITLE_LEN,
};
pub use mute::{ChattyTracker, MuteStore, CHATTY_THRESHOLD, CHATTY_WINDOW_MS};
pub use presence::{DesktopPresenceMap, WindowPresence, AWAY_TIMEOUT_MS};
