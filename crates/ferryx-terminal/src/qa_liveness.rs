//! The half of the private QA channel the PTY code touches: owned process identity, and the
//! hooks through which the backend's recorder observes local PTYs. Nothing here exists in a
//! normal build, and every hook is a no-op until the backend installs it.

use std::sync::{Arc, OnceLock};

use serde_json::Value;

use crate::PtySession;

pub mod owned_process_identity;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnedProcessIdentity {
    pub pid: u32,
    pub incarnation: String,
    pub executable: String,
    pub process_start: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapturedProcessIdentity {
    pub executable: String,
    pub process_start: String,
}

pub fn capture_owned_identity(pid: u32) -> Result<CapturedProcessIdentity, String> {
    let identity = owned_process_identity::capture(pid).map_err(|error| error.to_string())?;
    Ok(CapturedProcessIdentity {
        executable: identity.executable,
        process_start: identity.process_start,
    })
}

pub struct PtyQaHooks {
    pub ensure_local_owner_control: fn(),
    pub record_local_pty_create_request: fn(&str, &str) -> Option<String>,
    pub record_owned_pty_creation: fn(&Arc<PtySession>),
    pub record_local_pty_event: fn(
        &PtySession,
        &str,
        &str,
        Value,
        Option<OwnedProcessIdentity>,
        Result<(), String>,
    ) -> Option<String>,
    pub record_local_pty_missing_session: fn(&str, &str, Result<(), String>),
    pub observe_published_output: fn(&str, u64, bytes::Bytes),
}

static HOOKS: OnceLock<&'static PtyQaHooks> = OnceLock::new();

pub fn install_pty_hooks(hooks: &'static PtyQaHooks) {
    // The first installation wins; every caller installs the same backend table.
    let _ = HOOKS.set(hooks);
}

pub fn ensure_local_owner_control() {
    if let Some(hooks) = HOOKS.get() {
        (hooks.ensure_local_owner_control)();
    }
}

pub fn record_local_pty_create_request(session_id: &str, incarnation: &str) -> Option<String> {
    (HOOKS.get()?.record_local_pty_create_request)(session_id, incarnation)
}

pub fn record_owned_pty_creation(session: &Arc<PtySession>) {
    if let Some(hooks) = HOOKS.get() {
        (hooks.record_owned_pty_creation)(session);
    }
}

pub fn record_local_pty_event(
    session: &PtySession,
    operation: &str,
    kind: &str,
    payload: Value,
    identity: Option<OwnedProcessIdentity>,
    result: Result<(), String>,
) -> Option<String> {
    (HOOKS.get()?.record_local_pty_event)(session, operation, kind, payload, identity, result)
}

pub fn record_local_pty_missing_session(
    session_id: &str,
    operation: &str,
    result: Result<(), String>,
) {
    if let Some(hooks) = HOOKS.get() {
        (hooks.record_local_pty_missing_session)(session_id, operation, result);
    }
}

pub fn observe_published_output(session_id: &str, sequence: u64, bytes: bytes::Bytes) {
    if let Some(hooks) = HOOKS.get() {
        (hooks.observe_published_output)(session_id, sequence, bytes);
    }
}
