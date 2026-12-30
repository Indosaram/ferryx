use super::{process, OsPresence, PresenceError, PresenceMethod};
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

pub(super) const ACTION: &str = "org.keyferryx.approve";

impl OsPresence {
    /// Uses a selected pkcheck binary (also permits testing missing installations).
    ///
    /// # Errors
    /// Fails closed if the action, binary, session, or authorization is unavailable.
    pub fn confirm_with_pkcheck(
        &self,
        binary: &Path,
        timeout: Duration,
    ) -> Result<PresenceMethod, PresenceError> {
        if timeout.is_zero() {
            return Err(PresenceError::Timeout);
        }
        let started = Instant::now();
        let mut action = Command::new("pkaction");
        action.args(["--action-id", ACTION]);
        let installed = process::run(action, timeout)?;
        if !installed.status.success()
            || String::from_utf8_lossy(&installed.stdout).trim() != ACTION
        {
            return Err(PresenceError::Unavailable(format!(
                "polkit action {ACTION} is not installed"
            )));
        }
        let remaining = timeout
            .checked_sub(started.elapsed())
            .filter(|remaining| !remaining.is_zero())
            .ok_or(PresenceError::Timeout)?;
        let mut command = Command::new(binary);
        command.args([
            "--action-id",
            ACTION,
            "--allow-user-interaction",
            "--process",
            &std::process::id().to_string(),
        ]);
        let output = process::run(command, remaining)?;
        match output.status.code() {
            Some(0) => Ok(PresenceMethod::Polkit),
            Some(1 | 126) => Err(PresenceError::Denied),
            Some(2 | 3 | 127) => Err(PresenceError::Unavailable(
                String::from_utf8_lossy(&output.stderr).into_owned(),
            )),
            code => Err(PresenceError::Failed(format!(
                "pkcheck exited with {code:?}"
            ))),
        }
    }
}
