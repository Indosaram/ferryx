//! The terminal core's error, its IPC mapping and the remote failure it can carry.

use ferryx_foundation::ipc_error::{IpcError, IpcErrorCode};
use serde::{Deserialize, Serialize};
use serde_json::json;
use thiserror::Error;

use crate::admission_store;

#[derive(Error, Debug)]
pub enum PtyError {
    #[error("PTY session '{0}' not found")]
    SessionNotFound(String),

    #[error("Failed to create PTY: {0}")]
    PtyCreationError(String),

    #[error("Failed to spawn process: {0}")]
    SpawnError(String),

    #[error("PTY I/O error: {0}")]
    IoError(String),

    #[error("PTY input failed after {bytes_written} bytes: {message}")]
    InputError {
        bytes_written: usize,
        message: String,
    },

    #[error(transparent)]
    RemoteInput(#[from] RemoteFailure),

    #[error("PTY resize error: {0}")]
    ResizeError(String),

    #[error("PTY kill error: {0}")]
    KillError(String),

    /// The daemon-wide scrollback budget admits no further session. `limit` is
    /// `floor(budget_bytes / min_session_bytes)`: a session beyond it is refused rather than
    /// admitted with a silent zero-history allotment.
    #[error(
        "SESSION_CAPACITY_EXHAUSTED: this daemon admits at most {limit} concurrent sessions \
         (scrollback budget {budget_bytes} bytes / {min_session_bytes} bytes minimum history)"
    )]
    SessionCapacityExhausted {
        limit: usize,
        budget_bytes: usize,
        min_session_bytes: usize,
    },

    /// The durable admission log cannot be trusted, so no create is admitted.
    ///
    /// This is a refusal, not a transient failure: a damaged log hides an unknown number of
    /// reservations, so admitting would mean guessing the count.
    #[error("ADMISSION_STORE_UNUSABLE: {0}")]
    AdmissionStoreUnusable(String),

    #[error("Channel error: {0}")]
    ChannelError(String),

    #[error("General error: {0}")]
    Other(String),
}

impl PtyError {
    /// A refused admission is either the budget's typed capacity error or an unusable store.
    ///
    /// The second arm is not retryable and is not "unknown": the daemon cannot know its own
    /// reservation count, so the create is refused rather than admitted against a guess.
    pub fn from_admission_refusal(refusal: admission_store::AdmissionRefusal) -> Self {
        match refusal {
            admission_store::AdmissionRefusal::Capacity(error) => error,
            admission_store::AdmissionRefusal::StoreUnusable(error) => {
                Self::AdmissionStoreUnusable(error.to_string())
            }
        }
    }
}

impl From<PtyError> for IpcError {
    fn from(error: PtyError) -> Self {
        if let PtyError::InputError {
            bytes_written,
            message,
        } = error
        {
            return Self::new(IpcErrorCode::PtyIoError, message).with_details(json!({
                "inputWritten": bytes_written > 0,
                "bytesWritten": bytes_written,
                "partial": bytes_written > 0,
            }));
        }
        // The pane the user asked for was refused, not a transport failure: it keeps its own code
        // so the UI can say why, with the limit in details. The message is the PTY error's own, so
        // the code and the sentence a log reader greps for cannot drift apart.
        if let PtyError::SessionCapacityExhausted {
            limit,
            budget_bytes,
            min_session_bytes,
        } = &error
        {
            return Self::new(IpcErrorCode::SessionCapacityExhausted, error.to_string())
                .with_details(json!({
                    "limit": limit,
                    "budgetBytes": budget_bytes,
                    "minSessionHistoryBytes": min_session_bytes,
                }));
        }
        if let PtyError::AdmissionStoreUnusable(detail) = &error {
            return Self::new(IpcErrorCode::AdmissionStoreUnusable, error.to_string())
                .with_details(json!({ "detail": detail }));
        }
        let code = match error {
            PtyError::SessionNotFound(_) => IpcErrorCode::SessionNotFound,
            PtyError::PtyCreationError(_) => IpcErrorCode::PtyCreationError,
            PtyError::SpawnError(_) => IpcErrorCode::PtySpawnError,
            PtyError::IoError(_) | PtyError::InputError { .. } => IpcErrorCode::PtyIoError,
            PtyError::ResizeError(_) => IpcErrorCode::PtyResizeError,
            PtyError::KillError(_) => IpcErrorCode::PtyKillError,
            PtyError::ChannelError(_) => IpcErrorCode::ChannelError,
            PtyError::SessionCapacityExhausted { .. } => IpcErrorCode::SessionCapacityExhausted,
            PtyError::AdmissionStoreUnusable(_) => IpcErrorCode::AdmissionStoreUnusable,
            PtyError::Other(_) | PtyError::RemoteInput(_) => IpcErrorCode::InternalError,
        };
        Self::new(code, error.to_string())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum RemoteFailureKind {
    Transport,
    Authentication,
    Missing,
    Expired,
    Protocol,
    Busy,
    StaleGeneration,
    Disconnected,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
#[error("{kind:?}: {message}")]
pub struct RemoteFailure {
    pub kind: RemoteFailureKind,
    pub message: String,
    /// Who controls the pane instead, when a paired host refused it with `CONTROL_CONFLICT`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub holder: Option<String>,
    /// The host lets this client take the pane over when the user asks for it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub takeover: bool,
    /// When the holder's user took the pane; 0 for a holder that attached by itself, none from an
    /// older owner that does not say.
    #[serde(
        default,
        rename = "takenGeneration",
        skip_serializing_if = "Option::is_none"
    )]
    pub taken_generation: Option<u64>,
}
impl RemoteFailure {
    pub fn new(kind: RemoteFailureKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
            holder: None,
            takeover: false,
            taken_generation: None,
        }
    }
}
