//! Memory-only remote vault broker: no `vault.db`, no OS keystore, no disk writes.

use std::collections::HashMap;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use keyferryx_core::lease::{hash_executable, is_interpreter, render_argv, Purpose};
use tokio::process::Command;
use tokio::sync::watch;
use uuid::Uuid;
use zeroize::Zeroizing;

use crate::remote::attach_identity::AttachIdentity;

use super::redact::redact_secret;
use super::seal::open_lease_payload;
use super::{
    now_unix_secs, PinnedExecInvocation, PinnedExecOutcome, RemoteLeaseError, VaultLeaseGrantV1,
    VaultRevokeV1, ZeroizingRemoteGrant,
};

const DEFAULT_EXEC_TIMEOUT: Duration = Duration::from_secs(30);
const PRESERVED_ENV_VARS: &[&str] = &["PATH", "HOME", "LANG", "TERM"];

/// Remote-mode vault broker: holds only unsealed grants in memory and never touches `vault.db`
/// or the OS keystore.
pub struct RemoteVaultBroker {
    identity: AttachIdentity,
    machine_id: String,
    grants: Mutex<HashMap<Uuid, ZeroizingRemoteGrant>>,
    now_fn: Arc<dyn Fn() -> i64 + Send + Sync>,
    revocation_seq: watch::Sender<u64>,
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
        let (revocation_seq, _) = watch::channel(0_u64);
        Self {
            identity,
            machine_id,
            grants: Mutex::new(HashMap::new()),
            now_fn,
            revocation_seq,
        }
    }

    /// Subscribes to revocation-application events; increments each time [`Self::apply_revoke`]
    /// finishes updating the in-memory grant table.
    #[must_use]
    pub fn subscribe_revocation_applied(&self) -> watch::Receiver<u64> {
        self.revocation_seq.subscribe()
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
        let removed = {
            let mut grants = self.lock_grants();
            let before = grants.len();
            if revoke.revoke_all {
                grants.clear();
                before
            } else {
                grants.retain(|id, grant| {
                    revoke.lease_id != Some(*id)
                        && revoke.principal.as_deref() != Some(grant.principal.as_str())
                        && revoke.item_id != Some(grant.item_id)
                });
                before.saturating_sub(grants.len())
            }
        };
        self.revocation_seq
            .send_modify(|seq| *seq = seq.wrapping_add(1));
        removed
    }

    /// Executes the pinned program authorized by `lease_id`.
    ///
    /// Validates canonical executable hash and rendered argv BEFORE atomically reserving a use
    /// under the grant mutex, then spawns with a cleared environment and redacts stdout/stderr.
    /// A timed-out execution still consumes its reserved use.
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
        let purpose = self.inspect_purpose_for_exec(lease_id)?;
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

        // Atomically verify non-revoked, non-expired, and `uses < max_uses` AND reserve the use
        // under the mutex BEFORE spawning the child so concurrent callers cannot bypass `max_uses`
        // and timed-out children still consume their use.
        let (secret, uses) = self.reserve_use_for_exec(lease_id)?;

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

        let raw_stdout = Zeroizing::new(output.stdout);
        let raw_stderr = Zeroizing::new(output.stderr);
        let stdout = redact_secret(&String::from_utf8_lossy(&raw_stdout), secret.as_str());
        let stderr = redact_secret(&String::from_utf8_lossy(&raw_stderr), secret.as_str());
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

    fn inspect_purpose_for_exec(&self, lease_id: Uuid) -> Result<Purpose, RemoteLeaseError> {
        let now = (self.now_fn)();
        let mut grants = self.lock_grants();
        Ok(active_grant_mut(&mut grants, lease_id, now)?.purpose.clone())
    }

    fn reserve_use_for_exec(
        &self,
        lease_id: Uuid,
    ) -> Result<(Zeroizing<String>, u32), RemoteLeaseError> {
        let now = (self.now_fn)();
        let mut grants = self.lock_grants();
        let grant = active_grant_mut(&mut grants, lease_id, now)?;
        if grant.lease_token().is_empty() {
            return Err(RemoteLeaseError::Revoked);
        }
        grant.uses = grant
            .uses
            .checked_add(1)
            .ok_or(RemoteLeaseError::MaxUsesExceeded)?;
        Ok((Zeroizing::new(grant.secret_value().to_owned()), grant.uses))
    }

    fn remove_grant(&self, lease_id: Uuid) {
        self.lock_grants().remove(&lease_id);
    }
}

fn active_grant_mut(
    grants: &mut HashMap<Uuid, ZeroizingRemoteGrant>,
    lease_id: Uuid,
    now: i64,
) -> Result<&mut ZeroizingRemoteGrant, RemoteLeaseError> {
    match grants.get(&lease_id) {
        None => return Err(RemoteLeaseError::Revoked),
        Some(grant) if grant.expires_at <= now => {
            grants.remove(&lease_id);
            return Err(RemoteLeaseError::Expired);
        }
        Some(grant) if grant.uses >= grant.max_uses => {
            return Err(RemoteLeaseError::MaxUsesExceeded);
        }
        Some(_) => {}
    }
    grants.get_mut(&lease_id).ok_or(RemoteLeaseError::Revoked)
}
