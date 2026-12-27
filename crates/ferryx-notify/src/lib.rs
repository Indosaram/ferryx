//! Notification, attention lifecycle kernel, and headless OS permissions for Ferryx.
//!
//! The pure kernel modules (`arbitrator`, `diagnostics`, `kernel`, `model`, `mute`, `presence`)
//! contain zero I/O, zero OS APIs, and zero wall-clock calls so desktop, daemon, and TLA+ trace
//! verification share identical deterministic behavior. Headless notification models, settings
//! persistence, badge formatting, capture guard, click activation queue, waiter registry, and
//! system permission probes also live here (100% Tauri-free) so `ferryx-cli` and `hub_runtime`
//! stay independent of desktop GUI crates.

pub mod activation;
pub mod arbitrator;
pub mod badge;
pub mod capture_guard;
pub mod diagnostics;
pub mod kernel;
pub mod model;
pub mod mute;
pub mod notification_model;
pub mod permission;
pub mod permissions;
pub mod presence;
pub mod settings_store;
pub mod waiter_registry;
#[cfg(test)]
mod wire_vectors;

pub use arbitrator::{
    arbitrate_mobile_delivery, select_clear_withdrawals, BoundedLru, CaptureGuard,
    DesktopPresenceSummary, MobileDeliveryDecision, MobileDevicePresence, MobilePushPrefs,
    PushKind, SuppressReason,
};
pub use badge::format_badge_label;
pub use diagnostics::{DiagnosticEvent, NotificationDiagnostics, MAX_DIAGNOSTIC_EVENTS};
pub use kernel::{
    AttentionAction, AttentionInput, AttentionKernel, BannerContent, KernelEffect,
    KernelTraceEvent, BELL_COALESCE_WINDOW_MS, BELL_THROTTLE_MS, DONE_SETTLE_MS,
    MAX_EPHEMERAL_SYSTEM_ITEMS,
};
pub use model::{
    sanitize_text, truncate_text, AlertLoudness, AttentionCounts, AttentionItem, AttentionKey,
    AttentionKind, AttentionShelf, AttentionSnapshot, AttentionStatus, ChattyPrompt, FinishedMode,
    InitialTriage, LoudnessOverrides, NavigationTarget, NotificationSettings, NotifyError, PromptAction,
    SystemNoticeKind, LONG_TURN_MS, MAX_BODY_LEN, MAX_TITLE_LEN,
};
pub use mute::{ChattyTracker, MuteStore, CHATTY_THRESHOLD, CHATTY_WINDOW_MS};
pub use presence::{DesktopPresenceMap, WindowPresence, AWAY_TIMEOUT_MS};
