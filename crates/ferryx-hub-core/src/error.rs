use crate::lane_state::LaneTransitionError;

/// Recoverable hub failure. Callers log it; a hub error never takes down the daemon.
#[derive(Debug, thiserror::Error)]
pub enum HubError {
    #[error("{0}")]
    Config(String),
    #[error("{0}")]
    Message(String),
    #[error("Slack rejected {method}: {code}")]
    SlackRejected { method: String, code: String },
    #[error("telegram refused the call: {code} {description}")]
    TelegramRefused { code: u16, description: String },
    /// `code` is Discord's JSON error code, 0 when the body carried none.
    #[error("discord {what} failed: {status} {code} {detail}")]
    DiscordRefused {
        what: &'static str,
        status: u16,
        code: u64,
        detail: String,
    },
    /// A chat request that certainly posted nothing: it never left, or the platform refused it.
    #[error("{0}")]
    Unsent(String),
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
    /// A memory write larger than [`crate::text_guard::MEMORY_CONTENT_MAX_BYTES`]; wire code
    /// `MEMORY_TOO_LARGE`.
    #[error("MEMORY_TOO_LARGE: {0}")]
    MemoryTooLarge(String),
    /// A harness profile cannot be removed while a turn is actively running on it; wire code
    /// `HARNESS_IN_USE`.
    #[error("harness {0} is currently in use by a running turn")]
    HarnessInUse(String),
    /// An agent harness call that failed; `code` is its stable wire code.
    #[error("{code}: {message}")]
    Agent { code: &'static str, message: String },
    /// A turn from an untrusted trigger (an inbound webhook) refused because its harness cannot be
    /// held to supervised access; wire code `PERMISSION_UNENFORCED`.
    #[error("harness {0} cannot be held to supervised access, so it takes no webhook turns")]
    PermissionUnenforced(String),
    /// The database still has to be converted by the hub, or another hub holds it; wire code
    /// [`HUB_UPGRADE_PENDING`]. The message names what is pending.
    #[error("HUB_UPGRADE_PENDING: {0}; restart the hub to finish the update")]
    UpgradePending(String),
    /// The daemon or paired host does not know the operation; the text is its code and message.
    #[error("{0}")]
    Unsupported(String),
}

/// The wire code of [`HubError::UpgradePending`].
pub const HUB_UPGRADE_PENDING: &str = "HUB_UPGRADE_PENDING";

pub type Result<T> = std::result::Result<T, HubError>;

impl From<ferryx_hub_proto::ProtoError> for HubError {
    fn from(error: ferryx_hub_proto::ProtoError) -> Self {
        Self::Message(error.to_string())
    }
}

/// Why a chat platform will never take a message, however often it is sent again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PermanentRefusal {
    /// The chat it is addressed to cannot be written to.
    Address,
    /// The message itself is not acceptable.
    Content,
}

impl HubError {
    pub fn config(message: impl Into<String>) -> Self {
        Self::Config(message.into())
    }

    pub fn message(message: impl Into<String>) -> Self {
        Self::Message(message.into())
    }

    /// Whether sending the same message again can never succeed. A refusal the operator can lift
    /// (a revoked token, a missing scope), a rate limit and a transport failure are retried.
    pub fn permanent_refusal(&self) -> Option<PermanentRefusal> {
        match self {
            Self::SlackRejected { code, .. } => match code.as_str() {
                "channel_not_found"
                | "not_in_channel"
                | "is_archived"
                | "user_not_found"
                | "user_disabled"
                | "cannot_dm_bot"
                | "messages_tab_disabled"
                | "restricted_action"
                | "thread_not_found" => Some(PermanentRefusal::Address),
                "msg_too_long" | "no_text" | "invalid_blocks" | "invalid_blocks_format" => {
                    Some(PermanentRefusal::Content)
                }
                _ => None,
            },
            // Discord's own code says why where the status alone does not. A rejected token
            // (401), a rate limit (429) and a server error keep the message retryable.
            Self::DiscordRefused { status, code, .. } => match (*status, *code) {
                (401 | 429 | 500.., _) => None,
                (_, 10003 | 10004 | 10013 | 50001 | 50007 | 50008 | 50013) => {
                    Some(PermanentRefusal::Address)
                }
                (_, 40005 | 50006 | 50035) => Some(PermanentRefusal::Content),
                (403 | 404, _) => Some(PermanentRefusal::Address),
                (400 | 413, _) => Some(PermanentRefusal::Content),
                _ => None,
            },
            Self::TelegramRefused { code: 403, .. } => Some(PermanentRefusal::Address),
            Self::TelegramRefused {
                code: 400,
                description,
            } => Some(if description.contains("chat not found") {
                PermanentRefusal::Address
            } else {
                PermanentRefusal::Content
            }),
            _ => None,
        }
    }

    /// Whether a failed chat post certainly left nothing in the chat, so posting it again cannot
    /// duplicate it. False when the outcome is unknown (a timeout, an unreadable answer, which
    /// Telegram's client reports as a refusal with the HTTP status).
    pub fn certainly_unsent(&self) -> bool {
        match self {
            Self::Unsent(_) | Self::SlackRejected { .. } => true,
            Self::TelegramRefused { code, .. } => (400..500).contains(code),
            Self::DiscordRefused { status, .. } => (400..500).contains(status),
            _ => false,
        }
    }

    /// The stable wire code of a typed refusal; `None` for every other failure.
    pub fn code(&self) -> Option<&'static str> {
        match self {
            Self::LegacyLaneHistorical(_) => Some(crate::lane_state::LEGACY_LANE_HISTORICAL),
            Self::MemoryTooLarge(_) => Some(crate::text_guard::MEMORY_TOO_LARGE),
            Self::HarnessInUse(_) => Some("HARNESS_IN_USE"),
            Self::Agent { code, .. } => Some(code),
            Self::PermissionUnenforced(_) => Some("PERMISSION_UNENFORCED"),
            Self::UpgradePending(_) => Some(HUB_UPGRADE_PENDING),
            Self::Unsupported(_) => Some("UNSUPPORTED"),
            _ => None,
        }
    }
}
