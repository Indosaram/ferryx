//! Ownership of supervisor-owned agent sessions: what may be typed into one, and the legacy keys
//! of the retired nudge loop, which a release still clears.
//!
//! Silence of an owned session (launched by the supervisor, or handed over by the owner) is
//! watched by one system only: lane oversight ([`crate::lanes::oversight`]).

/// The legacy `hub_meta` key of the retired ownership nudge (unix seconds). Cleared on release.
pub const NUDGE_KEY_PREFIX: &str = "supervisor_owned_nudge:";
/// The legacy `hub_meta` key of the retired ownership stall escalation. Cleared on release.
pub const STALL_KEY_PREFIX: &str = "supervisor_owned_stall:";

/// Whether `text` is safe to type into an agent session.
///
/// Backticks and `$(` would be interpreted by the terminal/shell, so we refuse them.
pub fn safe_to_send(text: &str) -> bool {
    !text.contains('`') && !text.contains("$(")
}
