//! Blocking, one-decision OS user-presence confirmation. The broker never prompts on a TTY.

use serde::{Deserialize, Serialize};
use std::time::Duration;

mod helper;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
mod process;
mod protocol;
#[cfg(target_os = "linux")]
mod terminal;
#[cfg(target_os = "windows")]
mod windows;

pub use helper::HelperPresence;
pub use protocol::encode_helper_result;
#[cfg(target_os = "linux")]
pub use terminal::TerminalPrompt;

/// The OS mechanism which confirmed this decision.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PresenceMethod {
    LocalAuthentication,
    WindowsHello,
    Polkit,
    Scripted,
    RemoteAttested,
}

/// Presence never falls back to trusting the caller or a terminal response.
#[derive(Clone, Debug, Eq, PartialEq, thiserror::Error)]
pub enum PresenceError {
    #[error("user denied confirmation")]
    Denied,
    #[error("confirmation timed out")]
    Timeout,
    #[error("confirmation unavailable: {0}")]
    Unavailable(String),
    #[error("confirmation failed: {0}")]
    Failed(String),
}

/// A blocking confirmation boundary, safe to share between broker requests.
pub trait Presence: Send + Sync {
    /// Confirms exactly one decision, without caching an earlier approval.
    ///
    /// # Errors
    /// Returns a denial, timeout, or an unavailable/failed OS mechanism.
    fn confirm(&self, reason: &str, timeout: Duration) -> Result<PresenceMethod, PresenceError>;
}

/// Uses the current session's native authentication UI.
#[derive(Clone, Copy, Debug, Default)]
pub struct OsPresence;

impl Presence for OsPresence {
    fn confirm(&self, reason: &str, timeout: Duration) -> Result<PresenceMethod, PresenceError> {
        if timeout.is_zero() {
            return Err(PresenceError::Timeout);
        }
        if reason.trim().is_empty() {
            return Err(PresenceError::Failed("a reason is required".into()));
        }
        #[cfg(target_os = "macos")]
        return macos::confirm(reason, timeout);
        #[cfg(target_os = "windows")]
        return windows::confirm(reason, timeout);
        #[cfg(target_os = "linux")]
        return self.confirm_with_pkcheck(std::path::Path::new("pkcheck"), timeout);
        #[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
        Err(PresenceError::Unavailable("unsupported platform".into()))
    }
}

/// Ordered, single-use outcomes for tests. Never enabled in default builds.
#[cfg(any(test, feature = "scripted-presence"))]
#[derive(Debug)]
pub struct ScriptedPresence {
    outcomes: std::sync::Mutex<std::collections::VecDeque<Result<PresenceMethod, PresenceError>>>,
}

#[cfg(any(test, feature = "scripted-presence"))]
impl ScriptedPresence {
    /// Builds a script; an exhausted script fails closed.
    pub fn new(outcomes: impl IntoIterator<Item = Result<PresenceMethod, PresenceError>>) -> Self {
        Self {
            outcomes: std::sync::Mutex::new(outcomes.into_iter().collect()),
        }
    }
}

#[cfg(any(test, feature = "scripted-presence"))]
impl Presence for ScriptedPresence {
    fn confirm(&self, _reason: &str, _timeout: Duration) -> Result<PresenceMethod, PresenceError> {
        self.outcomes
            .lock()
            .map_err(|error| PresenceError::Failed(error.to_string()))?
            .pop_front()
            .unwrap_or_else(|| Err(PresenceError::Unavailable("script exhausted".into())))
    }
}

#[cfg(test)]
mod tests;
