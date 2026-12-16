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
    /// A contract entry point whose owning lane has not landed yet; wire code `NOT_IMPLEMENTED`.
    #[error("NOT_IMPLEMENTED: {0}")]
    NotImplemented(String),
    /// A memory write larger than [`crate::sync::MEMORY_CONTENT_MAX_BYTES`]; wire code
    /// `MEMORY_TOO_LARGE`.
    #[error("MEMORY_TOO_LARGE: {0}")]
    MemoryTooLarge(String),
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
            Self::NotImplemented(_) => Some(crate::supervisor_chat::ops::NOT_IMPLEMENTED),
            Self::MemoryTooLarge(_) => Some(crate::sync::MEMORY_TOO_LARGE),
            _ => None,
        }
    }
}
