//! What the retired engine's profile left in the hub data directory.

use serde_json::json;

/// Directory under the hub data directory the retired engine ran in; hubs that ran it keep it.
pub const PROFILE_DIRNAME: &str = "mhc-supervisor";

/// `{"memory":{"agent":"ferryx-supervisor"}}`: the omo memory component resolves the native
/// identity from this explicit value, so it is the same from any parent directory.
pub fn memory_identity_config() -> String {
    memory_identity_config_for(&crate::supervisor_home::SupervisorId::default())
}

/// [`memory_identity_config`] for `bot`: `ferryx-supervisor` for `default`,
/// `ferryx-supervisor-<id>` otherwise (D8).
pub fn memory_identity_config_for(bot: &crate::supervisor_home::SupervisorId) -> String {
    format!(
        "{}\n",
        json!({"memory": {"agent": crate::supervisor::memory_name_for(bot)}})
    )
}
