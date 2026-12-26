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

use ferryx_foundation::attach_identity::AttachIdentity;

use super::redact::redact_secret;
use super::seal::open_lease_payload;
use super::{
    now_unix_secs, PinnedExecInvocation, PinnedExecOutcome, RemoteLeaseError, VaultLeaseGrantV1,
    VaultRevokeV1, ZeroizingRemoteGrant,
};

const DEFAULT_EXEC_TIMEOUT: Duration = Duration::from_secs(30);
const PRESERVED_ENV_VARS: &[&str] = &["PATH", "HOME", "LANG", "TERM"];

pub struct RemoteVaultBroker {
    identity: AttachIdentity,
    machine_id: String,
    grants: Mutex<HashMap<Uuid, ZeroizingRemoteGrant>>,
    pin_leases: Mutex<HashMap<(String, String), Uuid>>,
    now_fn: Arc<dyn Fn() -> i64 + Send + Sync>,
    revocation_seq: watch::Sender<u64>,
}

impl RemoteVaultBroker {
    #[must_use]
    pub fn new(identity: AttachIdentity, machine_id: String) -> Self {
        Self::with_clock(identity, machine_id, Arc::new(now_unix_secs))
    }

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
            pin_leases: Mutex::new(HashMap::new()),
            now_fn,
            revocation_seq,
        }
    }

    #[must_use]
    pub fn subscribe_revocation_applied(&self) -> watch::Receiver<u64> {
        self.revocation_seq.subscribe()
    }

    #[must_use]
    pub fn active_grant_count(&self) -> usize {
        self.lock_grants().len()
    }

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
            secret_value: Zeroizing::new(payload.secret_value.clone()),
        };
        let mut grants = self.lock_grants();
        grants
            .entry(lease_id)
            .and_modify(|existing| {
                existing.expires_at = existing.expires_at.min(record.expires_at);
                existing.max_uses = record.max_uses;
            })
            .or_insert(record);
        Ok(lease_id)
    }

    #[must_use]
    pub fn grant_expiry(&self, lease_id: &Uuid) -> Option<i64> {
        self.lock_grants()
            .get(lease_id)
            .map(|grant| grant.expires_at)
    }

    /// The machine id and attach public key this broker opens grants with: the only values the
    /// master may seal a lease for this machine to.
    #[must_use]
    pub fn sealing_identity(&self) -> (&str, &str) {
        (&self.machine_id, &self.identity.public_key)
    }

    #[must_use]
    pub fn lease_for_pin(&self, pin: &str, item: &str) -> Option<Uuid> {
        let grants = self.lock_grants();
        let pins = self.lock_pin_leases();
        let lease_id = *pins.get(&(pin.to_owned(), item.to_owned()))?;
        let now = (self.now_fn)();
        let live = grants
            .get(&lease_id)
            .is_some_and(|grant| grant.expires_at > now && grant.uses < grant.max_uses);
        live.then_some(lease_id)
    }

    pub fn bind_pin(&self, pin: String, item: String, lease_id: Uuid) {
        self.lock_pin_leases().insert((pin, item), lease_id);
    }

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
        {
            let grants = self.lock_grants();
            self.lock_pin_leases()
                .retain(|_, lease_id| grants.contains_key(lease_id));
        }
        removed
    }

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

        let (canonical, actual_sha256) = hash_program_off_executor(program_path.clone()).await?;
        if is_interpreter(&canonical) && !interpreter_approved {
            return Err(RemoteLeaseError::InterpreterNotApproved);
        }
        if actual_sha256 != program_sha256 {
            self.remove_grant(lease_id);
            return Err(RemoteLeaseError::ProgramChanged);
        }

        let argv = render_argv(&argv_template, &invocation.params)
            .map_err(|error| RemoteLeaseError::InvalidRequest(error.to_string()))?;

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

    fn lock_pin_leases(&self) -> std::sync::MutexGuard<'_, HashMap<(String, String), Uuid>> {
        self.pin_leases
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn inspect_purpose_for_exec(&self, lease_id: Uuid) -> Result<Purpose, RemoteLeaseError> {
        let now = (self.now_fn)();
        let mut grants = self.lock_grants();
        Ok(active_grant_mut(&mut grants, lease_id, now)?
            .purpose
            .clone())
    }

    fn reserve_use_for_exec(
        &self,
        lease_id: Uuid,
    ) -> Result<(Zeroizing<String>, u32), RemoteLeaseError> {
        let now = (self.now_fn)();
        let mut grants = self.lock_grants();
        let grant = active_grant_mut(&mut grants, lease_id, now)?;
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

async fn hash_program_off_executor(
    program_path: std::path::PathBuf,
) -> Result<(std::path::PathBuf, [u8; 32]), RemoteLeaseError> {
    ferryx_foundation::task::spawn_blocking(move || {
        let canonical =
            std::fs::canonicalize(&program_path).map_err(|_| RemoteLeaseError::ProgramChanged)?;
        let sha256 = hash_executable(&canonical).map_err(|_| RemoteLeaseError::ProgramChanged)?;
        Ok((canonical, sha256))
    })
    .await
    .map_err(|_| RemoteLeaseError::ExecFailed("program hashing task failed".to_owned()))?
}
