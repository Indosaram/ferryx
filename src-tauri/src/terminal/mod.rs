use ferryx_foundation::ipc_error::{IpcError, IpcErrorCode};
use serde_json::json;
use thiserror::Error;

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
    RemoteInput(#[from] remote::RemoteFailure),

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

pub mod admission_store;
pub(crate) mod continue_startup;
pub(crate) mod foreground;
pub mod launch_startup;
pub mod manual_ssh;
pub(crate) mod metrics;
pub mod output_hub;
pub mod paired_daemon;
pub mod paired_runtime;
pub mod preferences;
pub mod program_status;
pub mod program_status_ingest;
pub mod protocol_dto;
pub mod pty;
#[cfg(all(feature = "local-split-qa", feature = "native-terminal"))]
pub(crate) mod qa_liveness;
#[cfg(all(feature = "local-split-qa", feature = "native-terminal"))]
pub use qa_liveness::run_exact_pid_probe;
pub mod remote;
#[cfg(test)]
mod remote_runtime_tests;
pub mod remote_status_key;
pub(crate) mod resume_cwd;
pub mod screen_mirror;
pub mod scrollback_budget;
pub mod service;
pub mod session;
pub mod shell;
pub mod spawn_env;
pub mod suspension;
#[cfg(windows)]
pub use suspension::windows::install_ownership_verifier;

pub use output_hub::*;
pub use preferences::*;
pub use protocol_dto::*;
pub use pty::*;
pub use scrollback_budget::*;
pub use service::*;
pub use session::*;
pub use shell::*;
pub use suspension::{
    classify_stop_source, resume_owned, stop_for_owned_suspension, ActuationReceipt, StopGuarantee,
    SuspensionError, SuspensionSource, SuspensionTarget,
};

/// The retained-scrollback ceiling a freshly created native terminal starts with, before the
/// output hub narrows it to its session's share. `create_native_terminal` sets the byte option to
/// this instead of leaving it unset, so even a parser built outside a session's accounting is
/// bounded rather than unbounded. It is the per-session cap, never the whole daemon budget: a GUI
/// pane parser lives outside the hub's accounting and is never narrowed afterwards, and the
/// 50,000-line preference still applies beneath it.
pub const NATIVE_SCROLLBACK_CEILING_BYTES: usize =
    if MAX_SESSION_HISTORY_BYTES < DEFAULT_SCROLLBACK_BUDGET_BYTES {
        MAX_SESSION_HISTORY_BYTES
    } else {
        DEFAULT_SCROLLBACK_BUDGET_BYTES
    };

/// The hard lower bound for any per-session byte ceiling: strictly above libghostty-vt's ~10 KiB
/// default, because `lifecycle.rs` replaces that default precisely to stop its premature pruning.
/// A ceiling at or below it would silently restore the pruning that change removed.
pub fn native_scrollback_floor_bytes() -> usize {
    LIBGHOSTTY_DEFAULT_SCROLLBACK_BYTES + 1
}

#[cfg(test)]
mod scrollback_budget_tests;
#[cfg(test)]
mod tests;
