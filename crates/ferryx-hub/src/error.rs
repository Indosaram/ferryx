use crate::lanes::state::LaneTransitionError;

/// Recoverable hub failure. Callers log it; a hub error never takes down the daemon.
#[derive(Debug, thiserror::Error)]
pub enum HubError {
    #[error("{0}")]
    Config(String),
    #[error("{0}")]
    Message(String),
    #[error("Slack rejected {method}: {code}")]
    SlackRejected { method: String, code: String },
    #[error("Slack attachment was not shared: {0}")]
    SlackNotShared(String),
    #[error(transparent)]
    Sql(#[from] sqlx::Error),
    #[error(transparent)]
    Migrate(#[from] sqlx::migrate::MigrateError),
    #[error(transparent)]
    Lane(#[from] LaneTransitionError),
    #[error("{0}")]
    Io(#[from] std::io::Error),
    /// A drive, reopen or send refused because the lane is legacy history; the message names
    /// the lane and points to adoption. Its wire code is [`HubError::code`].
    #[error("LEGACY_LANE_HISTORICAL: {0}")]
    LegacyLaneHistorical(String),
    /// A structured rejection returned by the `ferryx-browser` authority over its control socket
    /// (for example, `BROWSER_FORBIDDEN` for a missing eval grant or file capability, or
    /// `BROWSER_CONTROLLER_PAIRING_REQUIRED`).
    #[error("ferryx-browser error ({code}): {message}")]
    BrowserRejected {
        code: String,
        message: String,
        details: Option<serde_json::Value>,
    },
    /// A memory write larger than [`crate::sync::MEMORY_CONTENT_MAX_BYTES`]; wire code
    /// `MEMORY_TOO_LARGE`.
    #[error("MEMORY_TOO_LARGE: {0}")]
    MemoryTooLarge(String),
    /// A harness profile cannot be removed while a turn is actively running on it; wire code
    /// `HARNESS_IN_USE`.
    #[error("harness {0} is currently in use by a running turn")]
    HarnessInUse(String),
}

pub type Result<T> = std::result::Result<T, HubError>;

impl HubError {
    pub fn config(message: impl Into<String>) -> Self {
        Self::Config(message.into())
    }

    pub fn message(message: impl Into<String>) -> Self {
        Self::Message(message.into())
    }

    /// The stable wire code of a typed refusal; `None` for every other failure.
    pub fn code(&self) -> Option<&'static str> {
        match self {
            Self::LegacyLaneHistorical(_) => Some(crate::lanes::runner::LEGACY_LANE_HISTORICAL),
            Self::MemoryTooLarge(_) => Some(crate::sync::MEMORY_TOO_LARGE),
            Self::HarnessInUse(_) => Some("HARNESS_IN_USE"),
            _ => None,
        }
    }
}
