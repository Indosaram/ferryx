/// The largest JSON body an agent-control mutation route accepts.
pub const AGENT_CONTROL_HTTP_BODY_MAX: usize = 64 * 1024;

/// `wait` never blocks longer than this, whatever the caller asked.
pub const AGENT_CONTROL_TIMEOUT_MAX_MS: u64 = 300_000;

/// The `details` key of a machine-peer route's agent-control access refusal, and its value.
/// A same-account standby repairs its grant on the holder only on this refusal.
pub const REFUSAL_DETAIL: &str = "refusal";
pub const AGENT_CONTROL_REFUSAL: &str = "agentControl";

/// True when a machine error's `details` mark it as the agent-control access refusal.
pub fn is_agent_control_refusal(details: &serde_json::Map<String, serde_json::Value>) -> bool {
    details
        .get(REFUSAL_DETAIL)
        .and_then(serde_json::Value::as_str)
        == Some(AGENT_CONTROL_REFUSAL)
}
