use crate::model::AttentionKey;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Duration without human input after which a focused desktop window is treated as Away.
pub const AWAY_TIMEOUT_MS: u64 = 30_000;

/// Per-window focus and observation state keyed by native window label.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WindowPresence {
    pub focused: bool,
    pub activity_mode: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_session_ref: Option<String>,
    pub last_human_input_ms: u64,
}

impl WindowPresence {
    pub fn is_active_at(&self, now_ms: u64) -> bool {
        self.focused && now_ms.saturating_sub(self.last_human_input_ms) <= AWAY_TIMEOUT_MS
    }

    pub fn matches_key(&self, key: &AttentionKey) -> bool {
        match key {
            AttentionKey::Session { .. } => {
                self.activity_mode == "worktrees" && self.active_session_ref == key.session_ref()
            }
            AttentionKey::Mail { .. } => self.activity_mode == "mail",
            AttentionKey::SupervisorChat { .. } | AttentionKey::SupervisorGoal { .. } => {
                self.activity_mode == "supervisor"
            }
            AttentionKey::BrowserPage { .. } => self.activity_mode == "browser",
            // Approvals and system notices are never silently suppressed by window observation.
            AttentionKey::BrowserApproval { .. } | AttentionKey::System { .. } => false,
        }
    }
}

/// Authoritative map of open desktop application windows, keyed by native window label.
///
/// Keying by window label makes out-of-order OS blur/focus delivery across windows harmless:
/// Window A's late blur only updates entry `"A"`, leaving Window B's `"B"` entry focused.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DesktopPresenceMap {
    pub windows: BTreeMap<String, WindowPresence>,
}

impl DesktopPresenceMap {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set_focus(&mut self, window_label: &str, focused: bool, now_ms: u64) -> bool {
        let entry = self.windows.entry(window_label.to_string()).or_default();
        let mut changed = entry.focused != focused;
        if focused && !entry.focused && now_ms > entry.last_human_input_ms {
            entry.last_human_input_ms = now_ms;
            changed = true;
        }
        entry.focused = focused;
        changed
    }

    pub fn observe(
        &mut self,
        window_label: &str,
        activity_mode: String,
        active_session_ref: Option<String>,
        interacted_at_ms: Option<u64>,
    ) -> bool {
        let entry = self.windows.entry(window_label.to_string()).or_default();
        let prev = entry.clone();
        entry.activity_mode = activity_mode;
        entry.active_session_ref = active_session_ref;
        if let Some(ts) = interacted_at_ms {
            if ts > entry.last_human_input_ms {
                entry.last_human_input_ms = ts;
            }
        }
        *entry != prev
    }

    pub fn remove_window(&mut self, window_label: &str) -> bool {
        self.windows.remove(window_label).is_some()
    }

    pub fn is_window_focused_and_active(&self, window_label: &str, now_ms: u64) -> bool {
        self.windows
            .get(window_label)
            .is_some_and(|w| w.is_active_at(now_ms))
    }

    /// Decision 1-A: true IFF some window is focused, recently interacted (`<= 30_000ms`), and
    /// currently observing `key`.
    pub fn is_key_observed(&self, key: &AttentionKey, now_ms: u64) -> bool {
        self.windows
            .values()
            .any(|w| w.is_active_at(now_ms) && w.matches_key(key))
    }

    /// True if at least one desktop window is currently focused and within `AWAY_TIMEOUT_MS`.
    pub fn is_desktop_active(&self, now_ms: u64) -> bool {
        self.windows.values().any(|w| w.is_active_at(now_ms))
    }

    pub fn any_focused(&self) -> bool {
        self.windows.values().any(|w| w.focused)
    }

    pub fn observed_session(&self, now_ms: u64) -> Option<String> {
        self.windows.values().find_map(|w| {
            (w.is_active_at(now_ms) && w.activity_mode == "worktrees")
                .then(|| w.active_session_ref.clone())
                .flatten()
        })
    }

    /// Earliest timestamp after `now_ms` when a currently active window will expire into Away.
    pub fn next_away_deadline_ms(&self, now_ms: u64) -> Option<u64> {
        self.windows
            .values()
            .filter(|w| w.is_active_at(now_ms))
            .map(|w| {
                w.last_human_input_ms
                    .saturating_add(AWAY_TIMEOUT_MS)
                    .saturating_add(1)
            })
            .min()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn observed_session_skips_active_worktrees_window_with_no_active_session() {
        let mut presence = DesktopPresenceMap::new();
        presence.set_focus("a-main", true, 1_000);
        presence.observe("a-main", "worktrees".to_string(), None, Some(1_000));
        presence.set_focus("b-secondary", true, 1_000);
        presence.observe(
            "b-secondary",
            "worktrees".to_string(),
            Some("local:s1".to_string()),
            Some(1_000),
        );

        assert_eq!(
            presence.observed_session(1_500),
            Some("local:s1".to_string())
        );
    }
}
