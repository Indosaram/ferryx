//! Pending vault approvals as the daemon announces them.

use serde_json::Value;

/// Event the desktop approval card listens for (`ui/src/lib/vault.ts` `VAULT_APPROVALS_EVENT`).
/// Its payload is the whole pending list.
pub const VAULT_APPROVALS_EVENT: &str = "vault-approvals-changed";

/// One line naming who asks and for what, for notifications. It never names the item's value, and
/// the item itself only when the agent supplied its title.
#[must_use]
pub fn describe(approval: &Value) -> String {
    let who = approval
        .get("principal")
        .and_then(Value::as_str)
        .unwrap_or("An agent");
    let text = |pointer: &str| approval.pointer(pointer).and_then(Value::as_str);
    match text("/kind/kind") {
        Some("need") => format!("{who} needs {}", text("/kind/title").unwrap_or("a secret")),
        Some("register_agent") => format!("{who} asks to register with the vault"),
        _ => format!("{who} asks to use a secret"),
    }
}
