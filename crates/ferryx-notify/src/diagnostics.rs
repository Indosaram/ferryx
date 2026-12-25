use crate::model::{AttentionCounts, AttentionKey};
use crate::presence::WindowPresence;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, VecDeque};

/// Bounded ring capacity for notification diagnostics.
pub const MAX_DIAGNOSTIC_EVENTS: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiagnosticEvent {
    pub timestamp_ms: u64,
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<AttentionKey>,
    pub outcome: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// Snapshot of notification subsystem state and the last 64 transition/suppression events.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NotificationDiagnostics {
    pub gui_snapshot_present: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bundle_or_aumid: Option<String>,
    pub permission_summary: String,
    pub presence: BTreeMap<String, WindowPresence>,
    pub revision: u64,
    pub counts: AttentionCounts,
    pub events: VecDeque<DiagnosticEvent>,
}

impl NotificationDiagnostics {
    pub fn push_event(&mut self, event: DiagnosticEvent) {
        while self.events.len() >= MAX_DIAGNOSTIC_EVENTS {
            self.events.pop_front();
        }
        self.events.push_back(event);
    }
}
