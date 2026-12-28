use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum IpcErrorCode {
    WorktreeBusy,
    WorktreeLocked,
    WorktreeRemovedBranchRetained,
    WorktreeRemovedPruneFailed,
    DirtyWorktree,
    WriterAlreadyActive,
    WriterLeaseOwnerMismatch,
    UnmergedBranch,
    WorkspaceNotFound,
    WorkspaceAlreadyRegistered,
    WorktreeNotFound,
    WorktreeAlreadyExists,
    PathOutsideWorkspace,
    InvalidPath,
    InvalidNamespace,
    WorktreeSetupCommandInvalid,
    InvalidRepoRoot,
    GitError,
    GitNothingToCommit,
    GitPushRejected,
    GitNoRemote,
    IoError,
    ScanCancelled,
    ParseError,
    SessionNotFound,
    AgentResumeInvalid,
    AgentSessionConflict,
    DaemonProtocolMismatch,
    /// The running daemon predates the request; the change takes effect after a restart.
    DaemonUpgradeRequired,
    /// The daemon is retiring (control-v1 RetireWhenIdle / Shutdown) and accepts no new session.
    DaemonRetiring,
    /// An update is installed but the running daemon owner speaks another data protocol; it keeps
    /// its terminals and retires when they close. details: { runningVersion, liveSessions }.
    DaemonUpdatePending,
    /// A daemon owner is alive or cannot be identified, and it did not answer in time. Nothing
    /// was started or replaced.
    DaemonBusy,
    /// A daemon endpoint exists on this machine, but access was denied (e.g. socket permission
    /// denied or failed ownership/trust validation). Distinct from DAEMON_NOT_RUNNING.
    DaemonAccessDenied,
    /// Windows: the GUI runs in a job object that forbids breakaway, so a detached daemon would die
    /// with the GUI. Nothing was spawned.
    DaemonDetachUnavailable,
    BrowserNotFound,
    WebviewNotFound,
    BrowserUrlInvalid,
    BrowserUrlSchemeDenied,
    BrowserFindFailed,
    BrowserDownloadFailed,
    BrowserBoundsInvalid,
    BrowserCreateFailed,
    BrowserNavigationFailed,
    BrowserHistoryFailed,
    BrowserCookieImportFailed,
    BrowserCloseFailed,
    BrowserStaleRef,
    BrowserInvalidReference,
    BrowserNoTab,
    BrowserTabNotFound,
    BrowserHostUnavailable,
    BrowserDialogNotFound,
    BrowserDialogBlocking,
    BrowserDownloadCancelled,
    BrowserAutomationSnapshotStale,
    BrowserAutomationTargetNotFound,
    BrowserAutomationFailed,
    BrowserCliUnavailable,
    BrowserWaitTimeout,
    BrowserScreenshotFailed,
    /// The tab's site is pinned to the system engine, which keeps no store for the tab's profile
    /// on this platform (macOS WebKit has only the default store). details: { profile, site,
    /// engine }.
    BrowserProfileEngineUnavailable,
    PtyCreationError,
    PtySpawnError,
    /// The daemon-wide scrollback budget admits no further session. details: { limit,
    /// budgetBytes, minSessionHistoryBytes }. Never a silent zero-history allotment.
    SessionCapacityExhausted,
    /// The durable admission log cannot be trusted, so no session was admitted. details: { detail }.
    AdmissionStoreUnusable,
    PtyIoError,
    PtyResizeError,
    PtyKillError,
    ChannelError,
    NativeTerminalUnsupported,
    /// No GPU adapter or device: the native renderer cannot present, so the UI falls back to
    /// the DOM grid renderer instead of leaving a blank surface.
    NativeRendererUnavailable,
    CliFileCollision,
    CliDirectoryCollision,
    CliParentSymlinkDenied,
    CliPlatformUnsupported,
    CliExecutableNotFound,
    InvalidArgument,
    InternalError,
    Unsupported,
    // Local pane reliable split and liveness capability error codes
    UnsupportedCapability,
    SpawnRequestConflict,
    SpawnRequestExpired,
    SpawnEpochChanged,
    SpawnAttemptTimeout,
    SpawnCancelled,
    SessionIdConflict,
    // Paired host and machine protocol error codes (P08)
    SessionExpired,
    ParentSessionMismatch,
    Timeout,
    HostUnavailable,
    OperationOutcomeUnknown,
    OperationNotFound,
    OperationResultExpired,
    SessionOwnershipChanged,
    ControlConflict,
    StaleEpoch,
    StaleGeneration,
    PairedProxyUnavailable,
    PairedHostRemoteError,
    PairedHostInvalidResponse,
    PairedHostStaleGeneration,
    PairedHostRedirectRejected,
    Unauthorized,
    MachineAccessRequired,
    MachineOwnerUnsupported,
    MachineServiceUnavailable,
    InvalidRequest,
    UnsupportedPath,
    PayloadTooLarge,
    PermissionDenied,
    RateLimited,
    CapacityExceeded,
    DirectoryNotFound,
    ProjectNotFound,
    ProjectBusy,
    NotAGitRepository,
    BaseRefUnavailable,
    InvalidBaseRef,
    InvalidWorktree,
    WorkspaceIdMismatch,
    #[serde(rename = "GITHUB_ISSUE_REPOSITORY_MISMATCH")]
    GitHubIssueRepositoryMismatch,
    OutputLimitExceeded,
    RequestConflict,
    StaleRevision,
    AgentResumeUnsupported,
    AgentContinueUnsupported,
    AgentContinueConflict,
    AuthExpired,
    NotFound,
    MethodNotAllowed,
    ProcessNotFound,
    ProcessProtected,
    ProcessIdentityMismatch,
    /// Installing, rolling back or removing the Chromium engine failed.
    /// details: the engine_install::InstallError, tagged by `reason`.
    BrowserEngineInstallFailed,
    BrowserImportFailed,
    #[serde(untagged)]
    Custom(String),
}

impl std::fmt::Display for IpcErrorCode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let value = serde_json::to_value(self).map_err(|_| std::fmt::Error)?;
        f.write_str(value.as_str().ok_or(std::fmt::Error)?)
    }
}

impl IpcErrorCode {
    pub fn from_code_str(s: &str) -> Self {
        match s {
            "SESSION_NOT_FOUND" => Self::SessionNotFound,
            "PTY_IO_ERROR" => Self::PtyIoError,
            "SESSION_EXPIRED" => Self::SessionExpired,
            "PARENT_SESSION_MISMATCH" => Self::ParentSessionMismatch,
            "TIMEOUT" => Self::Timeout,
            "HOST_UNAVAILABLE" => Self::HostUnavailable,
            "OPERATION_OUTCOME_UNKNOWN" => Self::OperationOutcomeUnknown,
            "OPERATION_NOT_FOUND" => Self::OperationNotFound,
            "OPERATION_RESULT_EXPIRED" => Self::OperationResultExpired,
            "SESSION_OWNERSHIP_CHANGED" => Self::SessionOwnershipChanged,
            "CONTROL_CONFLICT" => Self::ControlConflict,
            "STALE_EPOCH" => Self::StaleEpoch,
            "STALE_GENERATION" => Self::StaleGeneration,
            "PAIRED_PROXY_UNAVAILABLE" => Self::PairedProxyUnavailable,
            "PAIRED_HOST_REMOTE_ERROR" => Self::PairedHostRemoteError,
            "PAIRED_HOST_INVALID_RESPONSE" => Self::PairedHostInvalidResponse,
            "PAIRED_HOST_STALE_GENERATION" => Self::PairedHostStaleGeneration,
            "PAIRED_HOST_REDIRECT_REJECTED" => Self::PairedHostRedirectRejected,
            "UNAUTHORIZED" => Self::Unauthorized,
            "MACHINE_ACCESS_REQUIRED" => Self::MachineAccessRequired,
            "MACHINE_OWNER_UNSUPPORTED" => Self::MachineOwnerUnsupported,
            "MACHINE_SERVICE_UNAVAILABLE" => Self::MachineServiceUnavailable,
            "INVALID_REQUEST" => Self::InvalidRequest,
            "INVALID_PATH" => Self::InvalidPath,
            "UNSUPPORTED_PATH" => Self::UnsupportedPath,
            "PAYLOAD_TOO_LARGE" => Self::PayloadTooLarge,
            "PERMISSION_DENIED" => Self::PermissionDenied,
            "RATE_LIMITED" => Self::RateLimited,
            "CAPACITY_EXCEEDED" => Self::CapacityExceeded,
            "DIRECTORY_NOT_FOUND" => Self::DirectoryNotFound,
            "PROJECT_NOT_FOUND" => Self::ProjectNotFound,
            "PROJECT_BUSY" => Self::ProjectBusy,
            "NOT_A_GIT_REPOSITORY" => Self::NotAGitRepository,
            "BASE_REF_UNAVAILABLE" => Self::BaseRefUnavailable,
            "INVALID_BASE_REF" => Self::InvalidBaseRef,
            "INVALID_WORKTREE" => Self::InvalidWorktree,
            "WORKSPACE_ID_MISMATCH" => Self::WorkspaceIdMismatch,
            "GITHUB_ISSUE_REPOSITORY_MISMATCH" => Self::GitHubIssueRepositoryMismatch,
            "WORKTREE_NOT_FOUND" => Self::WorktreeNotFound,
            "WORKTREE_SETUP_COMMAND_INVALID" => Self::WorktreeSetupCommandInvalid,
            "WORKTREE_BUSY" => Self::WorktreeBusy,
            "WORKTREE_EXISTS" | "WORKTREE_ALREADY_EXISTS" => Self::WorktreeAlreadyExists,
            "WORKTREE_LOCKED" => Self::WorktreeLocked,
            "DIRTY_WORKTREE" => Self::DirtyWorktree,
            "UNMERGED_BRANCH" => Self::UnmergedBranch,
            "WORKTREE_REMOVED_BRANCH_RETAINED" => Self::WorktreeRemovedBranchRetained,
            "WORKTREE_REMOVED_PRUNE_FAILED" => Self::WorktreeRemovedPruneFailed,
            "OUTPUT_LIMIT_EXCEEDED" => Self::OutputLimitExceeded,
            "REQUEST_CONFLICT" => Self::RequestConflict,
            "STALE_REVISION" => Self::StaleRevision,
            "AGENT_RESUME_UNSUPPORTED" => Self::AgentResumeUnsupported,
            "AGENT_CONTINUE_UNSUPPORTED" => Self::AgentContinueUnsupported,
            "AGENT_CONTINUE_CONFLICT" => Self::AgentContinueConflict,
            "AGENT_SESSION_CONFLICT" => Self::AgentSessionConflict,
            "AGENT_RESUME_INVALID" => Self::AgentResumeInvalid,
            "AUTH_EXPIRED" => Self::AuthExpired,
            "NOT_FOUND" => Self::NotFound,
            "METHOD_NOT_ALLOWED" => Self::MethodNotAllowed,
            "PROCESS_NOT_FOUND" => Self::ProcessNotFound,
            "PROCESS_PROTECTED" => Self::ProcessProtected,
            "PROCESS_IDENTITY_MISMATCH" => Self::ProcessIdentityMismatch,
            "BROWSER_IMPORT_FAILED" => Self::BrowserImportFailed,
            "INTERNAL_ERROR" => Self::InternalError,
            "UNSUPPORTED" => Self::Unsupported,
            "SESSION_ID_CONFLICT" => Self::SessionIdConflict,
            "SESSION_CAPACITY_EXHAUSTED" => Self::SessionCapacityExhausted,
            "ADMISSION_STORE_UNUSABLE" => Self::AdmissionStoreUnusable,
            "INVALID_ARGUMENT" => Self::InvalidArgument,
            "IO_ERROR" => Self::IoError,
            "PARSE_ERROR" => Self::ParseError,
            "GIT_ERROR" => Self::GitError,
            "GIT_NOTHING_TO_COMMIT" => Self::GitNothingToCommit,
            "GIT_PUSH_REJECTED" => Self::GitPushRejected,
            "GIT_NO_REMOTE" => Self::GitNoRemote,
            "SCAN_CANCELLED" => Self::ScanCancelled,
            "BROWSER_STALE_REF" => Self::BrowserStaleRef,
            "BROWSER_INVALID_REFERENCE" => Self::BrowserInvalidReference,
            "BROWSER_NO_TAB" => Self::BrowserNoTab,
            "BROWSER_TAB_NOT_FOUND" => Self::BrowserTabNotFound,
            "BROWSER_HOST_UNAVAILABLE" => Self::BrowserHostUnavailable,
            "BROWSER_DIALOG_NOT_FOUND" => Self::BrowserDialogNotFound,
            "BROWSER_DIALOG_BLOCKING" => Self::BrowserDialogBlocking,
            "BROWSER_DOWNLOAD_CANCELLED" => Self::BrowserDownloadCancelled,
            "BROWSER_AUTOMATION_SNAPSHOT_STALE" => Self::BrowserStaleRef,
            "BROWSER_AUTOMATION_TARGET_NOT_FOUND" => Self::BrowserInvalidReference,
            "BROWSER_NOT_FOUND" => Self::BrowserNotFound,
            "WEBVIEW_NOT_FOUND" => Self::WebviewNotFound,
            "BROWSER_URL_INVALID" => Self::BrowserUrlInvalid,
            "BROWSER_URL_SCHEME_DENIED" => Self::BrowserUrlSchemeDenied,
            "BROWSER_FIND_FAILED" => Self::BrowserFindFailed,
            "BROWSER_DOWNLOAD_FAILED" => Self::BrowserDownloadFailed,
            "BROWSER_BOUNDS_INVALID" => Self::BrowserBoundsInvalid,
            "BROWSER_CREATE_FAILED" => Self::BrowserCreateFailed,
            "BROWSER_NAVIGATION_FAILED" => Self::BrowserNavigationFailed,
            "BROWSER_HISTORY_FAILED" => Self::BrowserHistoryFailed,
            "BROWSER_COOKIE_IMPORT_FAILED" => Self::BrowserCookieImportFailed,
            "BROWSER_CLOSE_FAILED" => Self::BrowserCloseFailed,
            "BROWSER_AUTOMATION_FAILED" => Self::BrowserAutomationFailed,
            "BROWSER_CLI_UNAVAILABLE" => Self::BrowserCliUnavailable,
            "BROWSER_WAIT_TIMEOUT" => Self::BrowserWaitTimeout,
            "BROWSER_SCREENSHOT_FAILED" => Self::BrowserScreenshotFailed,
            "BROWSER_PROFILE_ENGINE_UNAVAILABLE" => Self::BrowserProfileEngineUnavailable,
            "UNSUPPORTED_CAPABILITY" => Self::UnsupportedCapability,
            "SPAWN_REQUEST_CONFLICT" => Self::SpawnRequestConflict,
            "SPAWN_REQUEST_EXPIRED" => Self::SpawnRequestExpired,
            "SPAWN_EPOCH_CHANGED" => Self::SpawnEpochChanged,
            "SPAWN_ATTEMPT_TIMEOUT" => Self::SpawnAttemptTimeout,
            "SPAWN_CANCELLED" => Self::SpawnCancelled,
            "DAEMON_RETIRING" => Self::DaemonRetiring,
            "DAEMON_UPDATE_PENDING" => Self::DaemonUpdatePending,
            "DAEMON_BUSY" => Self::DaemonBusy,
            "DAEMON_ACCESS_DENIED" => Self::DaemonAccessDenied,
            "DAEMON_DETACH_UNAVAILABLE" => Self::DaemonDetachUnavailable,
            "NATIVE_RENDERER_UNAVAILABLE" => Self::NativeRendererUnavailable,
            other => Self::Custom(other.to_string()),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IpcError {
    pub code: IpcErrorCode,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub details: Option<Value>,
}

impl IpcError {
    pub fn new(code: IpcErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            details: None,
        }
    }

    pub fn with_details(mut self, details: Value) -> Self {
        self.details = Some(details);
        self
    }

    pub fn internal(message: impl std::fmt::Display) -> Self {
        Self::new(IpcErrorCode::InternalError, message.to_string())
    }

    /// A native surface request carried an attach tuple the surface is no longer bound to.
    /// Keeps the benign `SESSION_NOT_FOUND` code older frontends drop, and adds
    /// `details.reason = "stale_tuple"` so a current frontend re-sends with its newer tuple.
    pub fn stale_attach_tuple(session_id: &str) -> Self {
        Self::new(
            IpcErrorCode::SessionNotFound,
            format!("Native terminal session {session_id} is bound to a newer attach tuple"),
        )
        .with_details(json!({ "reason": "stale_tuple", "sessionId": session_id }))
    }

    pub fn native_terminal_unsupported() -> Self {
        Self::new(
            IpcErrorCode::NativeTerminalUnsupported,
            "Native terminal support is not compiled into this build (cargo feature `native-terminal` is disabled)",
        )
    }

    pub fn unsupported_capability(message: impl Into<String>) -> Self {
        Self::new(IpcErrorCode::UnsupportedCapability, message)
    }

    pub fn spawn_request_conflict(message: impl Into<String>) -> Self {
        Self::new(IpcErrorCode::SpawnRequestConflict, message)
    }

    pub fn spawn_request_expired(message: impl Into<String>) -> Self {
        Self::new(IpcErrorCode::SpawnRequestExpired, message)
    }

    pub fn spawn_epoch_changed(message: impl Into<String>) -> Self {
        Self::new(IpcErrorCode::SpawnEpochChanged, message)
    }

    pub fn spawn_attempt_timeout(message: impl Into<String>) -> Self {
        Self::new(IpcErrorCode::SpawnAttemptTimeout, message)
    }

    pub fn spawn_cancelled(message: impl Into<String>) -> Self {
        Self::new(IpcErrorCode::SpawnCancelled, message)
    }
}

impl std::fmt::Display for IpcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.message)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_split_reliability_typed_error_codes_roundtrip() {
        let cases = [
            (
                IpcErrorCode::UnsupportedCapability,
                "UNSUPPORTED_CAPABILITY",
            ),
            (IpcErrorCode::SpawnRequestConflict, "SPAWN_REQUEST_CONFLICT"),
            (IpcErrorCode::SpawnRequestExpired, "SPAWN_REQUEST_EXPIRED"),
            (IpcErrorCode::SpawnEpochChanged, "SPAWN_EPOCH_CHANGED"),
            (IpcErrorCode::SpawnAttemptTimeout, "SPAWN_ATTEMPT_TIMEOUT"),
            (IpcErrorCode::SpawnCancelled, "SPAWN_CANCELLED"),
            (IpcErrorCode::SessionIdConflict, "SESSION_ID_CONFLICT"),
            (
                IpcErrorCode::SessionCapacityExhausted,
                "SESSION_CAPACITY_EXHAUSTED",
            ),
            (
                IpcErrorCode::AdmissionStoreUnusable,
                "ADMISSION_STORE_UNUSABLE",
            ),
            (IpcErrorCode::DaemonRetiring, "DAEMON_RETIRING"),
            (IpcErrorCode::DaemonUpdatePending, "DAEMON_UPDATE_PENDING"),
            (IpcErrorCode::DaemonBusy, "DAEMON_BUSY"),
            (IpcErrorCode::DaemonAccessDenied, "DAEMON_ACCESS_DENIED"),
            (
                IpcErrorCode::DaemonDetachUnavailable,
                "DAEMON_DETACH_UNAVAILABLE",
            ),
        ];
        for (code, wire) in cases {
            let encoded = serde_json::to_value(&code).expect("encode typed error");
            assert_eq!(encoded, json!(wire));
            assert_eq!(
                serde_json::from_value::<IpcErrorCode>(encoded).expect("decode typed error"),
                code
            );
            assert_eq!(IpcErrorCode::from_code_str(wire), code);
        }
    }

    #[test]
    fn test_ipc_error_code_custom_roundtrip() {
        let code = IpcErrorCode::Custom("MY_UNKNOWN_CODE".to_string());
        let json_str = serde_json::to_string(&code).unwrap();
        assert_eq!(json_str, "\"MY_UNKNOWN_CODE\"");
        let deserialized: IpcErrorCode = serde_json::from_str(&json_str).unwrap();
        assert_eq!(deserialized, code);

        let known = IpcErrorCode::SessionNotFound;
        let known_str = serde_json::to_string(&known).unwrap();
        assert_eq!(known_str, "\"SESSION_NOT_FOUND\"");
        let deserialized_known: IpcErrorCode = serde_json::from_str(&known_str).unwrap();
        assert_eq!(deserialized_known, known);

        let from_str = IpcErrorCode::from_code_str("CUSTOM_CODE_123");
        assert_eq!(
            from_str,
            IpcErrorCode::Custom("CUSTOM_CODE_123".to_string())
        );
    }

    #[test]
    fn test_browser_structured_recovery_error_codes() {
        let cases = vec![
            (
                IpcErrorCode::BrowserStaleRef,
                "\"BROWSER_STALE_REF\"",
                "BROWSER_STALE_REF",
            ),
            (
                IpcErrorCode::BrowserInvalidReference,
                "\"BROWSER_INVALID_REFERENCE\"",
                "BROWSER_INVALID_REFERENCE",
            ),
            (
                IpcErrorCode::BrowserNoTab,
                "\"BROWSER_NO_TAB\"",
                "BROWSER_NO_TAB",
            ),
            (
                IpcErrorCode::BrowserTabNotFound,
                "\"BROWSER_TAB_NOT_FOUND\"",
                "BROWSER_TAB_NOT_FOUND",
            ),
            (
                IpcErrorCode::BrowserHostUnavailable,
                "\"BROWSER_HOST_UNAVAILABLE\"",
                "BROWSER_HOST_UNAVAILABLE",
            ),
            (
                IpcErrorCode::BrowserDialogNotFound,
                "\"BROWSER_DIALOG_NOT_FOUND\"",
                "BROWSER_DIALOG_NOT_FOUND",
            ),
            (
                IpcErrorCode::BrowserDialogBlocking,
                "\"BROWSER_DIALOG_BLOCKING\"",
                "BROWSER_DIALOG_BLOCKING",
            ),
            (
                IpcErrorCode::BrowserDownloadCancelled,
                "\"BROWSER_DOWNLOAD_CANCELLED\"",
                "BROWSER_DOWNLOAD_CANCELLED",
            ),
        ];

        for (code, expected_json, code_str) in cases {
            let json = serde_json::to_string(&code).unwrap();
            assert_eq!(json, expected_json);
            let parsed = IpcErrorCode::from_code_str(code_str);
            assert_eq!(parsed, code);
        }

        // Aliased backwards compatibility: legacy strings map to structured recovery codes
        assert_eq!(
            IpcErrorCode::from_code_str("BROWSER_AUTOMATION_SNAPSHOT_STALE"),
            IpcErrorCode::BrowserStaleRef
        );
        assert_eq!(
            IpcErrorCode::from_code_str("BROWSER_AUTOMATION_TARGET_NOT_FOUND"),
            IpcErrorCode::BrowserInvalidReference
        );
    }
}
