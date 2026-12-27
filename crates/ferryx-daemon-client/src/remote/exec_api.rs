//! Authenticated non-interactive command execution stream over the remote gateway.
//!
//! `GET /api/v1/exec/stream` upgrades over the paired E2E Noise tunnel (or direct
//! adapter), validates `Machine` + `Control` + active revocation, spawns one child
//! process with piped stdin/stdout/stderr (no PTY), streams binary stdout/stderr
//! chunks back to the caller, and finishes with an `exit` JSON frame carrying the
//! real exit status.

pub const EXEC_CAPABILITY: &str = "execV1";

pub use ferryx_remote_core::gateway_targets::EXEC_SOCKET_TARGET;
