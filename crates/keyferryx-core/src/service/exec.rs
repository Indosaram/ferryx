//! Broker-spawned exec bound to a pinned program, hash and argv template.
//!
//! The program is the trust boundary: the agent never chooses an interpreter,
//! shell, or environment. Output redaction is defense in depth only.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use tokio::io::AsyncReadExt;
use tokio::process::Command;
use zeroize::Zeroizing;

use crate::audit::Event;
use crate::lease::{
    hash_executable, is_interpreter, render_argv, verify as verify_lease, verify_readonly, Purpose,
};

use super::broker::{now_secs, Broker};
use super::redact::redact;

/// Maximum bytes captured from each output stream.
pub const MAX_OUTPUT_BYTES: usize = 1024 * 1024;
/// Default wall-clock limit for one child process.
pub const DEFAULT_EXEC_TIMEOUT: Duration = Duration::from_secs(60);

/// Failures that refuse execution before any child is spawned.
#[derive(Debug, thiserror::Error)]
pub enum ExecError {
    #[error("lease_token is required")]
    MissingLease,
    #[error("lease is not an exec lease")]
    WrongPurpose,
    #[error("pinned program changed on disk")]
    ProgramChanged,
    #[error("requested program is not the program pinned by this lease")]
    ProgramMismatch,
    #[error("interpreter execution was not approved for this lease")]
    InterpreterRefused,
    #[error("argv parameters are invalid: {0}")]
    InvalidArgs(String),
    #[error("cwd must be an existing directory")]
    InvalidCwd,
    #[error("lease verification failed: {0}")]
    Lease(crate::lease::LeaseError),
    #[error("lease state failure: {0}")]
    LeaseState(crate::lease::LeaseStoreError),
    #[error("vault failure")]
    Store(crate::store::StoreError),
    #[error("broker failure: {0}")]
    Broker(String),
    #[error("audit failure: {0}")]
    Audit(String),
    #[error("failed to spawn the pinned program")]
    Spawn(std::io::Error),
    #[error("the pinned program timed out")]
    Timeout,
    #[error(transparent)]
    Provider(crate::provider::ProviderError),
}

impl ExecError {
    /// Stable machine-readable code sent on the wire.
    #[must_use]
    pub const fn code(&self) -> &'static str {
        match self {
            Self::MissingLease => "MISSING_LEASE",
            Self::WrongPurpose => "WRONG_PURPOSE",
            Self::ProgramChanged => "PROGRAM_CHANGED",
            Self::ProgramMismatch => "PROGRAM_MISMATCH",
            Self::InterpreterRefused => "INTERPRETER_REFUSED",
            Self::InvalidArgs(_) => "INVALID_ARGS",
            Self::InvalidCwd => "INVALID_CWD",
            Self::Lease(_) => "LEASE_FAILED",
            Self::LeaseState(_) => "LEASE_STATE_FAILED",
            Self::Store(_) => "STORE_FAILED",
            Self::Broker(_) => "BROKER_FAILED",
            Self::Audit(_) => "AUDIT_FAILED",
            Self::Spawn(_) => "SPAWN_FAILED",
            Self::Timeout => "EXEC_TIMEOUT",
            Self::Provider(error) => error.code(),
        }
    }
}

impl From<crate::lease::LeaseError> for ExecError {
    fn from(error: crate::lease::LeaseError) -> Self {
        Self::Lease(error)
    }
}
impl From<crate::lease::LeaseStoreError> for ExecError {
    fn from(error: crate::lease::LeaseStoreError) -> Self {
        Self::LeaseState(error)
    }
}
impl From<crate::store::StoreError> for ExecError {
    fn from(error: crate::store::StoreError) -> Self {
        Self::Store(error)
    }
}
impl From<std::io::Error> for ExecError {
    fn from(error: std::io::Error) -> Self {
        Self::Spawn(error)
    }
}

/// Result returned to the agent. Never contains the raw secret.
#[derive(Clone, Debug, Eq, PartialEq, serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub struct ExecResult {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
}

/// One agent exec request after JSON parsing.
pub struct ExecRequest<'a> {
    pub principal: &'a str,
    pub token: &'a str,
    pub params: &'a HashMap<String, String>,
    pub cwd: Option<&'a Path>,
    /// The program the caller asked to run, if it named one. A lease pins exactly one
    /// program; naming any other (an interpreter included) is refused before any spawn
    /// instead of being silently replaced by the pinned one.
    pub requested_program: Option<&'a Path>,
}

/// Executes one lease-pinned program with a cleared, minimal environment.
///
/// # Errors
/// Refuses with a stable code when the lease, pinned bytes, interpreter flag,
/// argv template or cwd fail validation.
pub async fn execute(
    broker: &Arc<Broker>,
    request: &ExecRequest<'_>,
) -> Result<ExecResult, ExecError> {
    let outcome = run(broker, request).await;
    let reason = outcome.as_ref().err().map(exec_denial_reason);
    if let Some(reason) = reason {
        broker
            .record_denied(Event::LeaseDenied, request.principal, None, None, reason)
            .map_err(|error| ExecError::Audit(error.to_string()))?;
    } else {
        broker
            .record(
                Event::LeaseUsed,
                request.principal,
                None,
                None,
                Some("exec".into()),
                None,
            )
            .map_err(|error| ExecError::Audit(error.to_string()))?;
    }
    outcome
}

fn exec_denial_reason(error: &ExecError) -> &'static str {
    match error {
        ExecError::Lease(crate::lease::LeaseError::Expired) => "lease_expired",
        ExecError::Lease(crate::lease::LeaseError::Revoked) | ExecError::LeaseState(_) => {
            "lease_revoked"
        }
        ExecError::Lease(crate::lease::LeaseError::MaxUsesExceeded) => "max_uses_exhausted",
        ExecError::ProgramChanged => "program_mismatch",
        ExecError::ProgramMismatch => "requested_program_mismatch",
        _ => "policy_deny",
    }
}

async fn run(broker: &Arc<Broker>, request: &ExecRequest<'_>) -> Result<ExecResult, ExecError> {
    let principal = request.principal;
    let token = request.token;
    let params = request.params;
    let cwd = request.cwd;
    let store = broker
        .store()
        .map_err(|error| ExecError::Broker(error.to_string()))?;
    let mut leases = broker
        .lease_state(&store)
        .map_err(|error| ExecError::Broker(error.to_string()))?;
    // Refuse unusable tokens before any filesystem probe. Otherwise a revoked
    // or expired token could distinguish PROGRAM_CHANGED from INVALID_CWD.
    let pending = verify_readonly(
        token,
        now_secs(),
        broker.config.machine_id_ref(),
        principal,
        &leases,
    )?;
    let program = prepare(&pending.purpose, params, cwd, request.requested_program)?;
    // Consume one use only after every refusal path has been cleared.
    verify_lease(
        token,
        now_secs(),
        broker.config.machine_id_ref(),
        principal,
        &mut leases,
    )?;
    let item_id = crate::store::ItemId::try_from(pending.item_id.to_string())
        .map_err(|_| ExecError::InvalidArgs("invalid item id".to_owned()))?;
    let item = store.get(&item_id)?;
    let title = item.item.title.clone();
    drop(leases);
    drop(store);
    let secret = broker
        .resolve_secret(item.item)
        .await
        .map_err(|error| match error {
            super::broker::BrokerError::Provider(error) => ExecError::Provider(error),
            other => ExecError::Broker(other.to_string()),
        })?;

    spawn(&program, cwd, &secret, &title).await
}

/// Runs an approved program with a value that another machine's broker sealed to this one.
///
/// The purpose must come from that broker, not from the requesting agent: the program bytes and
/// arguments are checked against it exactly as for a local lease.
///
/// # Errors
/// Refuses a changed program, an unapproved interpreter, invalid arguments or a missing cwd.
pub async fn run_sealed(
    purpose: &Purpose,
    cwd: Option<&Path>,
    secret: &Zeroizing<String>,
    title: &str,
) -> Result<ExecResult, ExecError> {
    let program = prepare(purpose, &HashMap::new(), cwd, None)?;
    spawn(&program, cwd, secret, title).await
}

struct PreparedProgram {
    path: PathBuf,
    args: Vec<String>,
    env_name: String,
}

fn prepare(
    purpose: &Purpose,
    params: &HashMap<String, String>,
    cwd: Option<&Path>,
    requested_program: Option<&Path>,
) -> Result<PreparedProgram, ExecError> {
    let Purpose::Exec {
        program_path,
        program_sha256,
        argv_template,
        env_name,
        interpreter_approved,
    } = purpose
    else {
        return Err(ExecError::WrongPurpose);
    };
    let canonical = std::fs::canonicalize(program_path).map_err(|_| ExecError::ProgramChanged)?;
    if canonical != *program_path || hash_executable(&canonical)? != *program_sha256 {
        return Err(ExecError::ProgramChanged);
    }
    if let Some(requested) = requested_program {
        let requested =
            std::fs::canonicalize(requested).unwrap_or_else(|_| requested.to_path_buf());
        if requested != canonical {
            return Err(ExecError::ProgramMismatch);
        }
    }
    if is_interpreter(&canonical) && !interpreter_approved {
        return Err(ExecError::InterpreterRefused);
    }
    let args = render_argv(argv_template, params).map_err(|error| match error {
        crate::lease::LeaseError::PatternMismatch(name) => {
            ExecError::InvalidArgs(format!("{name} failed its pattern"))
        }
        other => ExecError::InvalidArgs(other.to_string()),
    })?;
    if cwd.is_some_and(|cwd| !cwd.is_dir()) {
        return Err(ExecError::InvalidCwd);
    }
    Ok(PreparedProgram {
        path: canonical,
        args,
        env_name: env_name.clone(),
    })
}

async fn spawn(
    program: &PreparedProgram,
    cwd: Option<&Path>,
    secret: &Zeroizing<String>,
    title: &str,
) -> Result<ExecResult, ExecError> {
    let mut command = Command::new(&program.path);
    command
        .args(&program.args)
        .env_clear()
        .envs(minimal_env(&program.env_name, secret))
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    if let Some(cwd) = cwd {
        command.current_dir(cwd);
    }
    let mut child = command.spawn().map_err(ExecError::Spawn)?;
    let mut stdout = child
        .stdout
        .take()
        .ok_or_else(|| ExecError::Spawn(std::io::Error::other("stdout pipe unavailable")))?;
    let mut stderr = child
        .stderr
        .take()
        .ok_or_else(|| ExecError::Spawn(std::io::Error::other("stderr pipe unavailable")))?;
    let mut stdout_task = tokio::spawn(async move { read_bounded(&mut stdout).await });
    let mut stderr_task = tokio::spawn(async move { read_bounded(&mut stderr).await });
    let status = match tokio::time::timeout(DEFAULT_EXEC_TIMEOUT, child.wait()).await {
        Ok(result) => result.map_err(ExecError::Spawn)?,
        Err(_) => {
            child.kill().await.map_err(ExecError::Spawn)?;
            let _ = await_reader("stdout", &mut stdout_task).await?;
            let _ = await_reader("stderr", &mut stderr_task).await?;
            return Err(ExecError::Timeout);
        }
    };
    let stdout = await_reader("stdout", &mut stdout_task).await??;
    let stderr = await_reader("stderr", &mut stderr_task).await??;
    Ok(ExecResult {
        exit_code: status.code().unwrap_or(-1),
        stdout: redact(&stdout, secret.as_bytes(), title),
        stderr: redact(&stderr, secret.as_bytes(), title),
    })
}

const READER_DRAIN: Duration = Duration::from_secs(2);

async fn await_reader(
    name: &str,
    task: &mut tokio::task::JoinHandle<Result<Vec<u8>, std::io::Error>>,
) -> Result<Result<Vec<u8>, std::io::Error>, ExecError> {
    match tokio::time::timeout(READER_DRAIN, &mut *task).await {
        Ok(Ok(result)) => Ok(result),
        Ok(Err(error)) => Err(ExecError::Spawn(std::io::Error::other(error.to_string()))),
        Err(_) => {
            task.abort();
            Err(ExecError::Spawn(std::io::Error::other(format!(
                "{name} reader did not drain after kill"
            ))))
        }
    }
}

async fn read_bounded<R: tokio::io::AsyncRead + Unpin>(
    reader: &mut R,
) -> Result<Vec<u8>, std::io::Error> {
    let mut buf = vec![0_u8; MAX_OUTPUT_BYTES.saturating_add(1)];
    let mut used = 0;
    while used < MAX_OUTPUT_BYTES.saturating_add(1) {
        let read = reader.read(&mut buf[used..]).await?;
        if read == 0 {
            break;
        }
        used = used.saturating_add(read);
    }
    buf.truncate(used.min(MAX_OUTPUT_BYTES));
    Ok(buf)
}

fn minimal_env(env_name: &str, secret: &Zeroizing<String>) -> Vec<(String, String)> {
    let mut env = Vec::with_capacity(6);
    for name in ["PATH", "HOME", "LANG", "TERM"] {
        if let Ok(value) = std::env::var(name) {
            env.push((name.to_owned(), value));
        }
    }
    #[cfg(windows)]
    for name in ["SystemRoot", "USERPROFILE"] {
        if let Ok(value) = std::env::var(name) {
            env.push((name.to_owned(), value));
        }
    }
    env.push((env_name.to_owned(), secret.to_string()));
    env
}
