use super::{process, protocol, Presence, PresenceError, PresenceMethod};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

/// Only accepts a result from the stdout pipe of the helper it starts.
///
/// The executable path must be trusted by the broker, not supplied by an agent.
/// The nonce binds a response to a request; it is not a same-uid security boundary.
#[derive(Clone, Debug, Default)]
pub struct HelperPresence {
    executable: Option<PathBuf>,
}

impl HelperPresence {
    /// Selects a trusted helper executable; default uses `current_exe()`.
    pub fn new(executable: &Path) -> Self {
        Self {
            executable: Some(executable.to_path_buf()),
        }
    }
}

impl Presence for HelperPresence {
    fn confirm(&self, reason: &str, timeout: Duration) -> Result<PresenceMethod, PresenceError> {
        if timeout.is_zero() {
            return Err(PresenceError::Timeout);
        }
        let executable = match &self.executable {
            Some(path) => path.clone(),
            None => std::env::current_exe()
                .map_err(|error| PresenceError::Unavailable(error.to_string()))?,
        };
        let mut random = [0_u8; 32];
        getrandom::fill(&mut random).map_err(|error| PresenceError::Failed(error.to_string()))?;
        let nonce: String = random.iter().map(|byte| format!("{byte:02x}")).collect();
        let mut command = Command::new(executable);
        command
            .args([
                "presence-helper",
                "--reason",
                reason,
                "--timeout",
                &timeout.as_secs_f64().to_string(),
            ])
            .env("KEYFERRYX_PRESENCE_NONCE", &nonce);
        // Parent deadline is authoritative, including startup and pipe handling.
        let output = process::run(command, timeout)?;
        protocol::parse_helper_output(&output.stdout, &nonce, output.status.code())
    }
}
