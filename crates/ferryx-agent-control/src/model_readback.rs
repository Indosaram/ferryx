//! The model each pane's agent said it started on, from its own SessionStart hook.
//!
//! claude and codex name their model in the SessionStart hook payload (`"model"`); the hook
//! reporter forwards it on the agent-state report, and the daemon notes it here per pane. A
//! supervisor lane launched with a pinned model reads it back before it sends the brief, so a
//! worker never runs on a model the owner did not pin. The latest report per pane wins; a pane
//! that never reported has none. In memory only: a restarted daemon has no readings, and a
//! lane launched before the restart is not read back again.
use std::collections::HashMap;
use std::sync::OnceLock;

use parking_lot::Mutex;

/// Longest model id kept, in characters.
pub const MAX_MODEL_CHARS: usize = 128;

/// Panes kept; the oldest reading is dropped past this, so a long-lived daemon stays bounded.
const MAX_PANES: usize = 4096;

#[derive(Default)]
struct Readings {
    by_session: HashMap<String, (u64, String)>,
    next: u64,
}

fn readings() -> &'static Mutex<Readings> {
    static READINGS: OnceLock<Mutex<Readings>> = OnceLock::new();
    READINGS.get_or_init(|| Mutex::new(Readings::default()))
}

/// A model id as reported, trimmed and bounded; `None` when blank or not printable.
pub fn clean_model(model: &str) -> Option<String> {
    let model = model.trim();
    if model.is_empty() || model.chars().any(char::is_control) {
        return None;
    }
    Some(model.chars().take(MAX_MODEL_CHARS).collect())
}

/// Notes the model `session_id`'s agent reported.
pub fn note(session_id: &str, model: &str) {
    let Some(model) = clean_model(model) else {
        return;
    };
    let mut readings = readings().lock();
    readings.next += 1;
    let stamp = readings.next;
    readings
        .by_session
        .insert(session_id.to_owned(), (stamp, model));
    if readings.by_session.len() > MAX_PANES {
        if let Some(oldest) = readings
            .by_session
            .iter()
            .min_by_key(|(_, (stamp, _))| *stamp)
            .map(|(session, _)| session.clone())
        {
            readings.by_session.remove(&oldest);
        }
    }
}

/// The model `session_id`'s agent last reported, if it did.
pub fn reported(session_id: &str) -> Option<String> {
    readings()
        .lock()
        .by_session
        .get(session_id)
        .map(|(_, model)| model.clone())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_latest_report_per_pane_is_kept_and_bad_ids_are_dropped() {
        assert_eq!(reported("readback-pane-a"), None);
        note("readback-pane-a", " claude-opus-5-5 ");
        assert_eq!(
            reported("readback-pane-a").as_deref(),
            Some("claude-opus-5-5")
        );
        note("readback-pane-a", "claude-haiku-5-5");
        assert_eq!(
            reported("readback-pane-a").as_deref(),
            Some("claude-haiku-5-5")
        );
        note("readback-pane-a", "  ");
        note("readback-pane-a", "bad\nid");
        assert_eq!(
            reported("readback-pane-a").as_deref(),
            Some("claude-haiku-5-5")
        );
        assert_eq!(reported("readback-pane-b"), None);
        assert_eq!(
            clean_model(&"m".repeat(MAX_MODEL_CHARS + 9)).map(|model| model.len()),
            Some(MAX_MODEL_CHARS)
        );
    }
}
