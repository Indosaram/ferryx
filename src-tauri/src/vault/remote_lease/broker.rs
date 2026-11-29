//! Memory-only remote vault broker: no `vault.db`, no OS keystore, no disk writes.

use std::collections::HashMap;
use std::fmt;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use keyferryx_core::lease::{hash_executable, is_interpreter, render_argv, Purpose};
use tokio::process::Command;
use uuid::Uuid;
use zeroize::Zeroizing;

use crate::remote::attach_identity::AttachIdentity;

use super::redact::{redact_secret, REDACTED};
use super::seal::open_lease_payload;
use super::{now_unix_secs, RemoteLeaseError, VaultLeaseGrantV1, VaultRevokeV1};

const DEFAULT_EXEC_TIMEOUT: Duration = Duration::from_secs(30);
const PRESERVED_ENV_VARS: &[&str] = &["PATH", "HOME", "LANG", "TERM"];

/// One unsealed remote lease held solely in zeroizing memory.
pub struct ZeroizingRemoteGrant {
    pub lease_id: Uuid,
    pub item_id: Uuid,
    pub principal: String,
    pub item_title: String,
    pub purpose: Purpose,
    pub expires_at: i64,
    pub max_uses: u32,
    pub uses: u32,
    lease_token: Zeroizing<String>,
    secret_value: Zeroizing<String>,
}

impl ZeroizingRemoteGrant {
    #[must_use]
    pub(crate) fn secret_value(&self) -> &str {
        &self.secret_value
    }

    #[must_use]
    pub(crate) fn lease_token(&self) -> &str {
        &self.lease_token
    }
}

impl fmt::Debug for ZeroizingRemoteGrant {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ZeroizingRemoteGrant")
            .field("lease_id", &self.lease_id)
            .field("item_id", &self.item_id)
            .field("principal", &self.principal)
            .field("item_title", &self.item_title)
            .field("expires_at", &self.expires_at)
            .field("max_uses", &self.max_uses)
            .field("uses", &self.uses)
            .field("lease_token", &REDACTED)
            .field("secret_value", &REDACTED)
            .finish()
    }
}

/// Inputs for one pinned program execution on the remote machine.
#[derive(Clone, Debug)]
pub struct PinnedExecInvocation {
    pub params: HashMap<String, String>,
    pub cwd: PathBuf,
    pub timeout: Option<Duration>,
}

/// Redacted result of one pinned execution.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PinnedExecOutcome {
    pub exit_code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    pub uses: u32,
}

/// Remote-mode vault broker: holds only unsealed grants in memory and never touches `vault.db`
/// or the OS keystore.
pub struct RemoteVaultBroker {
    identity: AttachIdentity,
    machine_id: String,
    grants: Mutex<HashMap<Uuid, ZeroizingRemoteGrant>>,
    now_fn: Arc<dyn Fn() -> i64 + Send + Sync>,
}

impl RemoteVaultBroker {
    /// Creates a memory-only remote broker bound to `machine_id` and its attach identity.
    #[must_use]
    pub fn new(identity: AttachIdentity, machine_id: String) -> Self {
        Self::with_clock(identity, machine_id, Arc::new(now_unix_secs))
    }

    /// Creates a remote broker with an injectable clock for deterministic expiry tests.
    #[must_use]
    pub fn with_clock(
        identity: AttachIdentity,
        machine_id: String,
        now_fn: Arc<dyn Fn() -> i64 + Send + Sync>,
    ) -> Self {
        Self {
            identity,
            machine_id,
            grants: Mutex::new(HashMap::new()),
            now_fn,
        }
    }

    /// Number of active in-memory grants.
    #[must_use]
    pub fn active_grant_count(&self) -> usize {
        self.lock_grants().len()
    }

    /// Unseals `grant` directly into `Zeroizing` memory. Never writes to disk or logs.
    ///
    /// # Errors
    /// Returns [`RemoteLeaseError::UnsealFailed`], [`RemoteLeaseError::HttpExecutedOnMasterOnly`],
    /// [`RemoteLeaseError::UnsupportedPurpose`], or [`RemoteLeaseError::Expired`].
    pub fn unseal_grant(&self, grant: &VaultLeaseGrantV1) -> Result<Uuid, RemoteLeaseError> {
        let payload = open_lease_payload(
            &self.identity,
            &self.machine_id,
            grant.lease_id,
            &grant.sealed_payload_b64,
        )?;
        match &payload.purpose {
            Purpose::Exec { .. } => {}
            Purpose::Http { .. } => return Err(RemoteLeaseError::HttpExecutedOnMasterOnly),
            _ => return Err(RemoteLeaseError::UnsupportedPurpose),
        }
        let now = (self.now_fn)();
        if payload.expires_at <= now || grant.expires_at <= now {
            return Err(RemoteLeaseError::Expired);
        }
        let lease_id = payload.lease_id;
        let record = ZeroizingRemoteGrant {
            lease_id,
            item_id: payload.item_id,
            principal: payload.principal.clone(),
            item_title: payload.item_title.clone(),
            purpose: payload.purpose.clone(),
            expires_at: payload.expires_at.min(grant.expires_at),
            max_uses: payload.max_uses,
            uses: 0,
            lease_token: Zeroizing::new(payload.lease_token.clone()),
            secret_value: Zeroizing::new(payload.secret_value.clone()),
        };
        let mut grants = self.lock_grants();
        grants.insert(lease_id, record);
        Ok(lease_id)
    }

    /// Immediately removes and zeroizes every grant matching `revoke`.
    pub fn apply_revoke(&self, revoke: &VaultRevokeV1) -> usize {
        let mut grants = self.lock_grants();
        let before = grants.len();
        if revoke.revoke_all {
            grants.clear();
            return before;
        }
        grants.retain(|id, grant| {
            revoke.lease_id != Some(*id)
                && revoke.principal.as_deref() != Some(grant.principal.as_str())
                && revoke.item_id != Some(grant.item_id)
        });
        before.saturating_sub(grants.len())
    }

    /// Executes the pinned program authorized by `lease_id`.
    ///
    /// Verifies non-revoked, non-expired, `max_uses`, canonical executable re-hash,
    /// interpreter approval, cleared environment, and stdout/stderr secret redaction.
    ///
    /// # Errors
    /// Returns [`RemoteLeaseError::Revoked`], [`RemoteLeaseError::Expired`],
    /// [`RemoteLeaseError::MaxUsesExceeded`], [`RemoteLeaseError::ProgramChanged`],
    /// [`RemoteLeaseError::InterpreterNotApproved`], or [`RemoteLeaseError::ExecFailed`].
    pub async fn execute_pinned(
        &self,
        lease_id: Uuid,
        invocation: PinnedExecInvocation,
    ) -> Result<PinnedExecOutcome, RemoteLeaseError> {
        let (purpose, secret, _token) = self.checkout_for_exec(lease_id)?;
        let Purpose::Exec {
            program_path,
            program_sha256,
            argv_template,
            env_name,
            interpreter_approved,
        } = purpose
        else {
            return Err(RemoteLeaseError::UnsupportedPurpose);
        };

        let canonical = std::fs::canonicalize(&program_path)
            .map_err(|_| RemoteLeaseError::ProgramChanged)?;
        if is_interpreter(&canonical) && !interpreter_approved {
            return Err(RemoteLeaseError::InterpreterNotApproved);
        }
        let actual_sha256 =
            hash_executable(&canonical).map_err(|_| RemoteLeaseError::ProgramChanged)?;
        if actual_sha256 != program_sha256 {
            self.remove_grant(lease_id);
            return Err(RemoteLeaseError::ProgramChanged);
        }

        let argv = render_argv(&argv_template, &invocation.params)
            .map_err(|error| RemoteLeaseError::InvalidRequest(error.to_string()))?;

        let mut command = Command::new(&canonical);
        command
            .args(&argv)
            .current_dir(&invocation.cwd)
            .env_clear()
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        for key in PRESERVED_ENV_VARS {
            if let Some(value) = std::env::var_os(key) {
                command.env(key, value);
            }
        }
        command.env(&env_name, secret.as_str());

        let child = command
            .spawn()
            .map_err(|error| RemoteLeaseError::ExecFailed(error.to_string()))?;
        let budget = invocation.timeout.unwrap_or(DEFAULT_EXEC_TIMEOUT);
        let output = tokio::time::timeout(budget, child.wait_with_output())
            .await
            .map_err(|_| RemoteLeaseError::ExecFailed("pinned program timed out".to_owned()))?
            .map_err(|error| RemoteLeaseError::ExecFailed(error.to_string()))?;

        let uses = self.record_use(lease_id)?;
        let stdout = redact_secret(&String::from_utf8_lossy(&output.stdout), secret.as_str());
        let stderr = redact_secret(&String::from_utf8_lossy(&output.stderr), secret.as_str());
        Ok(PinnedExecOutcome {
            exit_code: output.status.code(),
            stdout,
            stderr,
            uses,
        })
    }

    fn lock_grants(&self) -> std::sync::MutexGuard<'_, HashMap<Uuid, ZeroizingRemoteGrant>> {
        self.grants
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn checkout_for_exec(
        &self,
        lease_id: Uuid,
    ) -> Result<(Purpose, Zeroizing<String>, Zeroizing<String>), RemoteLeaseError> {
        let now = (self.now_fn)();
        let mut grants = self.lock_grants();
        let Some(grant) = grants.get(&lease_id) else {
            return Err(RemoteLeaseError::Revoked);
        };
        if grant.expires_at <= now {
            grants.remove(&lease_id);
            return Err(RemoteLeaseError::Expired);
        }
        if grant.uses >= grant.max_uses {
            return Err(RemoteLeaseError::MaxUsesExceeded);
        }
        Ok((
            grant.purpose.clone(),
            Zeroizing::new(grant.secret_value().to_owned()),
            Zeroizing::new(grant.lease_token().to_owned()),
        ))
    }

    fn record_use(&self, lease_id: Uuid) -> Result<u32, RemoteLeaseError> {
        let mut grants = self.lock_grants();
        let Some(grant) = grants.get_mut(&lease_id) else {
            return Err(RemoteLeaseError::Revoked);
        };
        grant.uses = grant
            .uses
            .checked_add(1)
            .ok_or(RemoteLeaseError::MaxUsesExceeded)?;
        Ok(grant.uses)
    }

    fn remove_grant(&self, lease_id: Uuid) {
        self.lock_grants().remove(&lease_id);
    }
}
