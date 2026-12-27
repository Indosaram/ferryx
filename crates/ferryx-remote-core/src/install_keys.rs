use serde::{Deserialize, Serialize};

pub const INSTALL_KEY_PREFIX: &str = "fxk_";
pub const INSTALL_KEY_DEFAULT_TTL_SECS: u64 = 3600;
pub const INSTALL_KEY_MIN_TTL_SECS: u64 = 600;
pub const INSTALL_KEY_MAX_TTL_SECS: u64 = 86_400;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct InstallCommand {
    pub sh: String,
    pub ps1: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct IssueInstallKeyResponse {
    pub key_id: String,
    pub key: String,
    pub expires_at: u64,
    pub install_command: InstallCommand,
}

/// Requested TTL clamped to `[INSTALL_KEY_MIN_TTL_SECS, INSTALL_KEY_MAX_TTL_SECS]`.
pub fn clamp_install_key_ttl(requested: Option<u64>) -> u64 {
    requested
        .unwrap_or(INSTALL_KEY_DEFAULT_TTL_SECS)
        .clamp(INSTALL_KEY_MIN_TTL_SECS, INSTALL_KEY_MAX_TTL_SECS)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ttl_is_clamped_to_the_allowed_range() {
        assert_eq!(clamp_install_key_ttl(None), 3600);
        assert_eq!(clamp_install_key_ttl(Some(1)), 600);
        assert_eq!(clamp_install_key_ttl(Some(7200)), 7200);
        assert_eq!(clamp_install_key_ttl(Some(10_000_000)), 86_400);
    }
}
