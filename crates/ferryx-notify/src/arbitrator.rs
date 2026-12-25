use crate::model::{AlertLoudness, FinishedMode, LoudnessOverrides};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, VecDeque};
use std::hash::Hash;

/// Screen-capture and privacy presence for alert suppression.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CaptureGuard {
    #[serde(default)]
    pub screen_captured: bool,
    #[serde(default)]
    pub privacy_silence: bool,
}

impl CaptureGuard {
    pub fn from_report(screen_captured: Option<bool>, privacy_silence: Option<bool>) -> Self {
        Self {
            screen_captured: screen_captured == Some(true),
            privacy_silence: privacy_silence.unwrap_or(false),
        }
    }

    pub fn suppresses_alerts(self) -> bool {
        self.screen_captured || self.privacy_silence
    }
}

/// Mobile push alert categories routed through [`arbitrate_mobile_delivery`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum PushKind {
    Decision,
    Finished,
    Error,
    GoalReport,
    ChatReply,
}

impl PushKind {
    pub fn default_loudness(self) -> AlertLoudness {
        match self {
            Self::Decision => AlertLoudness::TimeSensitive,
            Self::Error | Self::GoalReport | Self::ChatReply => AlertLoudness::Active,
            Self::Finished => AlertLoudness::Passive,
        }
    }

    pub fn state_str(self) -> &'static str {
        match self {
            Self::Decision => "decision",
            Self::Finished => "finished",
            Self::Error => "error",
            Self::GoalReport => "goalReport",
            Self::ChatReply => "chatReply",
        }
    }
}

/// Mobile recipient device state at arbitration time.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MobileDevicePresence {
    pub device_id: String,
    pub foreground: bool,
    pub capture_guard: CaptureGuard,
    pub last_report_ms: u64,
}

/// Per-device mobile push preferences.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MobilePushPrefs {
    pub needs_input: bool,
    pub finished_mode: FinishedMode,
    pub error_enabled: bool,
    pub loudness: LoudnessOverrides,
}

impl Default for MobilePushPrefs {
    fn default() -> Self {
        Self {
            needs_input: true,
            finished_mode: FinishedMode::LongTurns,
            error_enabled: true,
            loudness: LoudnessOverrides::default(),
        }
    }
}

impl MobilePushPrefs {
    pub fn resolve_loudness(&self, kind: PushKind) -> AlertLoudness {
        let override_loudness = match kind {
            PushKind::Decision => self.loudness.decision,
            PushKind::Finished => self.loudness.finished,
            PushKind::Error => self.loudness.error,
            PushKind::GoalReport | PushKind::ChatReply => None,
        };
        override_loudness.unwrap_or_else(|| kind.default_loudness())
    }

    pub fn allows(&self, kind: PushKind, turn_duration_ms: Option<u64>) -> bool {
        match kind {
            PushKind::Decision => self.needs_input,
            PushKind::Finished => self.finished_mode.allows_ms(turn_duration_ms),
            PushKind::Error => self.error_enabled,
            PushKind::GoalReport => self.needs_input,
            PushKind::ChatReply => match turn_duration_ms {
                Some(_) => self.finished_mode.allows_ms(turn_duration_ms),
                None => true,
            },
        }
    }
}

/// Summary of desktop observation state for mobile push arbitration.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DesktopPresenceSummary {
    pub any_focused: bool,
    pub active_recently: bool,
    #[serde(default)]
    pub privacy_silence: bool,
}

/// Why a mobile push delivery was suppressed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SuppressReason {
    Muted,
    AlreadyClaimed,
    ScreenCaptured,
    PrivacySilence,
    DeviceForeground,
    DesktopActive,
    PreferenceDisabled,
}

/// Result of arbitrating a single mobile push delivery for `(episode, device)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum MobileDeliveryDecision {
    #[serde(rename_all = "camelCase")]
    EmitMobilePush { loudness: AlertLoudness },
    #[serde(rename_all = "camelCase")]
    Suppress { reason: SuppressReason },
}

/// Deterministic bounded insertion-order map used for `(episode_id, surface_id)` claims.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoundedLru<K, V>
where
    K: Ord + Clone,
{
    capacity: usize,
    entries: BTreeMap<K, V>,
    order: VecDeque<K>,
}

impl<K, V> BoundedLru<K, V>
where
    K: Ord + Clone,
{
    pub fn new(capacity: usize) -> Self {
        Self {
            capacity: capacity.max(1),
            entries: BTreeMap::new(),
            order: VecDeque::new(),
        }
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn contains(&self, key: &K) -> bool {
        self.entries.contains_key(key)
    }

    pub fn get(&self, key: &K) -> Option<&V> {
        self.entries.get(key)
    }

    pub fn insert(&mut self, key: K, value: V) {
        if !self.entries.contains_key(&key) {
            while self.entries.len() >= self.capacity {
                if let Some(oldest) = self.order.pop_front() {
                    self.entries.remove(&oldest);
                } else {
                    break;
                }
            }
            self.order.push_back(key.clone());
        }
        self.entries.insert(key, value);
    }

    pub fn remove(&mut self, key: &K) -> Option<V> {
        if let Some(val) = self.entries.remove(key) {
            self.order.retain(|k| k != key);
            Some(val)
        } else {
            None
        }
    }
}

/// Pure mobile push arbitration shared across all 4/5 push paths (`Decision`, `Finished`, `Error`,
/// `GoalReport`, `ChatReply`).
///
/// Strict precedence order:
/// 1. `muted`
/// 2. `already_claimed` (at-most-once per `(episode_id, device_id)`)
/// 3. `CaptureGuard` (`screen_captured` then `privacy_silence`)
/// 4. `device.foreground` (live snapshot renders in-app; no push or dead alertChip)
/// 5. `desktop_presence.any_focused && desktop_presence.active_recently && kind == Finished`
/// 6. `prefs` (`needs_input`, `finished_mode`, `error_enabled`)
#[allow(clippy::too_many_arguments)]
pub fn arbitrate_mobile_delivery(
    kind: PushKind,
    muted: bool,
    already_claimed: bool,
    capture_guard: CaptureGuard,
    device: &MobileDevicePresence,
    desktop_presence: DesktopPresenceSummary,
    prefs: &MobilePushPrefs,
    turn_duration_ms: Option<u64>,
) -> MobileDeliveryDecision {
    if muted {
        return MobileDeliveryDecision::Suppress {
            reason: SuppressReason::Muted,
        };
    }
    if already_claimed {
        return MobileDeliveryDecision::Suppress {
            reason: SuppressReason::AlreadyClaimed,
        };
    }
    let effective_guard = CaptureGuard {
        screen_captured: capture_guard.screen_captured || device.capture_guard.screen_captured,
        privacy_silence: capture_guard.privacy_silence
            || device.capture_guard.privacy_silence
            || desktop_presence.privacy_silence,
    };
    if effective_guard.screen_captured {
        return MobileDeliveryDecision::Suppress {
            reason: SuppressReason::ScreenCaptured,
        };
    }
    if effective_guard.privacy_silence {
        return MobileDeliveryDecision::Suppress {
            reason: SuppressReason::PrivacySilence,
        };
    }
    if device.foreground {
        return MobileDeliveryDecision::Suppress {
            reason: SuppressReason::DeviceForeground,
        };
    }
    if desktop_presence.any_focused
        && desktop_presence.active_recently
        && kind == PushKind::Finished
    {
        return MobileDeliveryDecision::Suppress {
            reason: SuppressReason::DesktopActive,
        };
    }
    if !prefs.allows(kind, turn_duration_ms) {
        return MobileDeliveryDecision::Suppress {
            reason: SuppressReason::PreferenceDisabled,
        };
    }
    MobileDeliveryDecision::EmitMobilePush {
        loudness: prefs.resolve_loudness(kind),
    }
}

/// Selects mobile `device_id`s that received an alert for `structural_key` so `kind: "clear"`
/// withdrawal pushes can be dispatched when the desktop acknowledges the episode, and clears
/// their pending delivered state.
pub fn select_clear_withdrawals(
    delivered_by_structural_key: &mut BTreeMap<String, Vec<String>>,
    structural_key: &str,
) -> Vec<String> {
    let Some(mut devices) = delivered_by_structural_key.remove(structural_key) else {
        return Vec::new();
    };
    devices.sort();
    devices.dedup();
    devices
}

#[cfg(test)]
mod tests {
    use super::*;

    fn idle_device() -> MobileDevicePresence {
        MobileDevicePresence {
            device_id: "phone-1".into(),
            foreground: false,
            capture_guard: CaptureGuard::default(),
            last_report_ms: 1_000,
        }
    }

    #[test]
    fn desktop_privacy_silence_suppresses_all_mobile_push_kinds() {
        let device = idle_device();
        let prefs = MobilePushPrefs {
            needs_input: true,
            finished_mode: FinishedMode::EveryTurn,
            error_enabled: true,
            loudness: LoudnessOverrides::default(),
        };
        let desktop = DesktopPresenceSummary {
            any_focused: false,
            active_recently: false,
            privacy_silence: true,
        };
        for kind in [
            PushKind::Decision,
            PushKind::Finished,
            PushKind::Error,
            PushKind::GoalReport,
            PushKind::ChatReply,
        ] {
            let decision = arbitrate_mobile_delivery(
                kind,
                false,
                false,
                CaptureGuard::default(),
                &device,
                desktop,
                &prefs,
                Some(90_000),
            );
            assert_eq!(
                decision,
                MobileDeliveryDecision::Suppress {
                    reason: SuppressReason::PrivacySilence
                },
                "expected desktop privacy_silence to suppress {kind:?}"
            );
        }
    }

    #[test]
    fn goal_report_respects_needs_input_preference() {
        let device = idle_device();
        let prefs_disabled = MobilePushPrefs {
            needs_input: false,
            finished_mode: FinishedMode::EveryTurn,
            error_enabled: true,
            loudness: LoudnessOverrides::default(),
        };
        assert!(!prefs_disabled.allows(PushKind::GoalReport, None));
        assert_eq!(
            arbitrate_mobile_delivery(
                PushKind::GoalReport,
                false,
                false,
                CaptureGuard::default(),
                &device,
                DesktopPresenceSummary::default(),
                &prefs_disabled,
                None,
            ),
            MobileDeliveryDecision::Suppress {
                reason: SuppressReason::PreferenceDisabled
            }
        );

        let prefs_enabled = MobilePushPrefs {
            needs_input: true,
            ..prefs_disabled
        };
        assert!(prefs_enabled.allows(PushKind::GoalReport, None));
        assert_eq!(
            arbitrate_mobile_delivery(
                PushKind::GoalReport,
                false,
                false,
                CaptureGuard::default(),
                &device,
                DesktopPresenceSummary::default(),
                &prefs_enabled,
                None,
            ),
            MobileDeliveryDecision::EmitMobilePush {
                loudness: AlertLoudness::Active
            }
        );
    }
}
