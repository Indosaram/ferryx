//! Authenticated non-interactive command execution stream and detached async job API
//! over the remote gateway.
//!
//! `GET /api/v1/exec/stream` upgrades over the paired E2E Noise tunnel (or direct
//! adapter), validates `Machine` + `Control` + active revocation, spawns one child
//! process with piped stdin/stdout/stderr (no PTY), streams binary stdout/stderr
//! chunks back to the caller, and finishes with an `exit` JSON frame carrying the
//! real exit status.
//!
//! `/api/v1/exec/jobs*` provides server-managed detached async command jobs that
//! survive client disconnects and relay idle timeouts with bounded ring-buffer
//! output capture, TTL garbage collection, device-revocation enforcement, and
//! cross-platform process-tree teardown.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

pub const EXEC_CAPABILITY: &str = "execV1";
pub const EXEC_JOBS_CAPABILITY: &str = "execJobsV1";

/// Default per-job ring-buffer retention cap (4 MiB).
pub const EXEC_JOB_DEFAULT_MAX_OUTPUT_BYTES: usize = 4 * 1024 * 1024;
/// Default byte slice returned per `GET /api/v1/exec/jobs/{id}/output` call (256 KiB).
pub const EXEC_JOB_DEFAULT_OUTPUT_LIMIT: usize = 256 * 1024;
/// Hard ceiling on `limit` query param for `GET /api/v1/exec/jobs/{id}/output` (1 MiB).
pub const EXEC_JOB_MAX_OUTPUT_LIMIT: usize = 1024 * 1024;
/// Response body budget for `ExecJobOutput` over the paired-host client (covers 1 MiB raw +
/// base64 + JSON envelope).
pub const EXEC_JOB_OUTPUT_JSON_MAX_BYTES: usize = 4 * 1024 * 1024;

pub use ferryx_remote_core::gateway_targets::EXEC_SOCKET_TARGET;

/// Validates a detached job identifier for safe URL path interpolation and lookup.
pub fn valid_exec_job_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExecJobStartRequest {
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_id: Option<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ExecJobStatus {
    Running,
    Completed,
    Failed,
    Signaled,
    Cancelled,
}

impl ExecJobStatus {
    pub fn is_terminal(self) -> bool {
        !matches!(self, Self::Running)
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Signaled => "signaled",
            Self::Cancelled => "cancelled",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExecJobSummary {
    pub job_id: String,
    pub status: ExecJobStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signal: Option<i32>,
    pub elapsed_ms: u64,
    pub output_byte_cursor: u64,
    pub base_offset: u64,
    pub truncated: bool,
    pub created_at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at_ms: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ExecJobOutputStream {
    Stdout,
    Stderr,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExecJobOutputChunk {
    pub stream: ExecJobOutputStream,
    pub offset: u64,
    pub data: String,
    pub data_base64: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExecJobOutputResponse {
    pub job_id: String,
    pub status: ExecJobStatus,
    pub offset: u64,
    pub next_offset: u64,
    pub total_bytes: u64,
    pub base_offset: u64,
    pub truncated: bool,
    pub dropped_bytes: u64,
    pub eof: bool,
    pub data: String,
    pub data_base64: String,
    #[serde(default)]
    pub chunks: Vec<ExecJobOutputChunk>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExecJobSignalRequest {
    pub signal: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExecJobSignalResponse {
    pub job_id: String,
    pub signal: String,
    pub delivered: bool,
    pub status: ExecJobStatus,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExecJobDeleteResponse {
    pub job_id: String,
    pub deleted: bool,
    pub was_running: bool,
}
