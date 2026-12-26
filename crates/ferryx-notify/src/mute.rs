use crate::model::ChattyPrompt;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, VecDeque};

/// Rolling window (in milliseconds) used by [`ChattyTracker`].
pub const CHATTY_WINDOW_MS: u64 = 60_000;
/// Number of background alerts within [`CHATTY_WINDOW_MS`] that marks a session chatty.
pub const CHATTY_THRESHOLD: u32 = 10;

/// Per-session rolling-window burst tracker for background alerts.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChattyTracker {
    events: BTreeMap<String, VecDeque<u64>>,
}

impl ChattyTracker {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn record_alert(
        &mut self,
        session_ref: &str,
        now_ms: u64,
        muted: bool,
    ) -> Option<ChattyPrompt> {
        if session_ref.trim().is_empty() {
            return None;
        }
        let window = self.events.entry(session_ref.to_string()).or_default();
        while window
            .front()
            .is_some_and(|ts| now_ms.saturating_sub(*ts) >= CHATTY_WINDOW_MS)
        {
            window.pop_front();
        }
        window.push_back(now_ms);
        let count = window.len() as u32;
        if count >= CHATTY_THRESHOLD {
            Some(ChattyPrompt {
                session_ref: session_ref.to_string(),
                count,
                muted,
            })
        } else {
            None
        }
    }

    pub fn alert_count(&mut self, session_ref: &str, now_ms: u64) -> u32 {
        let Some(window) = self.events.get_mut(session_ref) else {
            return 0;
        };
        while window
            .front()
            .is_some_and(|ts| now_ms.saturating_sub(*ts) >= CHATTY_WINDOW_MS)
        {
            window.pop_front();
        }
        window.len() as u32
    }

    pub fn clear_session(&mut self, session_ref: &str) {
        self.events.remove(session_ref);
    }

    pub fn prune_key(&mut self, session_ref: &str) {
        self.events.remove(session_ref);
    }

    pub fn expire_stale(&mut self, now_ms: u64) {
        self.events.retain(|_, window| {
            while window
                .front()
                .is_some_and(|ts| now_ms.saturating_sub(*ts) >= CHATTY_WINDOW_MS)
            {
                window.pop_front();
            }
            !window.is_empty()
        });
    }

    pub fn tracked_session_count(&self) -> usize {
        self.events.len()
    }
}

/// Persisted session mute set paired with [`ChattyTracker`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MuteStore {
    pub muted_sessions: BTreeSet<String>,
    #[serde(default)]
    pub chatty: ChattyTracker,
}

impl MuteStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set_muted(&mut self, session_ref: &str, muted: bool) -> bool {
        if session_ref.trim().is_empty() {
            return false;
        }
        if muted {
            self.muted_sessions.insert(session_ref.to_string())
        } else {
            self.muted_sessions.remove(session_ref)
        }
    }

    pub fn is_muted(&self, session_ref: &str) -> bool {
        self.muted_sessions.contains(session_ref)
    }

    pub fn muted_list(&self) -> Vec<String> {
        self.muted_sessions.iter().cloned().collect()
    }

    pub fn record_background_alert(
        &mut self,
        session_ref: &str,
        now_ms: u64,
    ) -> Option<ChattyPrompt> {
        let muted = self.is_muted(session_ref);
        self.chatty.record_alert(session_ref, now_ms, muted)
    }

    pub fn clear_session(&mut self, session_ref: &str) {
        self.muted_sessions.remove(session_ref);
        self.chatty.clear_session(session_ref);
    }

    /// Removes only transient burst-tracking history for `session_ref`, preserving any mute flag.
    pub fn prune_key(&mut self, session_ref: &str) {
        self.chatty.prune_key(session_ref);
    }

    /// Expires rolling-window burst entries older than [`CHATTY_WINDOW_MS`].
    pub fn expire_stale(&mut self, now_ms: u64) {
        self.chatty.expire_stale(now_ms);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prune_key_removes_chatty_history_without_clearing_mute() {
        let mut store = MuteStore::new();
        store.set_muted("local:s1", true);
        store.record_background_alert("local:s1", 1_000);
        assert_eq!(store.chatty.tracked_session_count(), 1);

        store.prune_key("local:s1");
        assert_eq!(store.chatty.tracked_session_count(), 0);
        assert!(store.is_muted("local:s1"));
    }

    #[test]
    fn expire_stale_drops_expired_chatty_entries() {
        let mut store = MuteStore::new();
        store.record_background_alert("local:old", 1_000);
        store.record_background_alert("local:fresh", 50_000);
        assert_eq!(store.chatty.tracked_session_count(), 2);

        store.expire_stale(1_000 + CHATTY_WINDOW_MS);
        assert_eq!(store.chatty.tracked_session_count(), 1);
        assert_eq!(
            store
                .chatty
                .alert_count("local:old", 1_000 + CHATTY_WINDOW_MS),
            0
        );
        assert_eq!(
            store
                .chatty
                .alert_count("local:fresh", 1_000 + CHATTY_WINDOW_MS),
            1
        );
    }
}
