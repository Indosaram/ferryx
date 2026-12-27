//! Turning sync on, getting the key onto a new device, recovery, reset and turning it off.
//!
//! * The first device to turn sync on creates the key, claims the account's key id with a
//!   compare-and-set (so two first devices cannot both win), and shows the recovery secret once.
//! * A later device looks for a copy of the key sealed to its vault device id (written by a
//!   device that already has the key, after the vault approved this device with a SAS), and
//!   opens it through its own vault broker. Without one it waits in "needs key" until a copy
//!   appears or the user types the recovery secret.
//! * Reset makes a new key and replaces the account's key id, which deletes every record on the
//!   server; each device then uploads its data again under the new key.

use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
use serde::{Deserialize, Serialize};

use ferryx_remote_core::browser_sync::SyncMeta;
use ferryx_vault::browser_sync_keys::SealedSyncKey;

use super::crypto::SyncKey;
use super::model::KEYS;
use super::state::SyncConfig;
use super::{SyncContext, SyncError};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "camelCase")]
pub enum EnableOutcome {
    /// This device made the key. Show the recovery secret now; it is not shown again.
    #[serde(rename_all = "camelCase")]
    Created { recovery_secret: String },
    /// This device got the key from another device's sealed copy, or already had it.
    Joined,
    /// Sync is on but this device has no key yet.
    NeedsKey,
}

/// Default human-readable name for this machine when enabling sync without an explicit label.
#[must_use]
pub fn default_device_name() -> String {
    let raw = std::env::var("HOSTNAME")
        .ok()
        .or_else(|| std::env::var("COMPUTERNAME").ok())
        .unwrap_or_default();
    let trimmed: String = raw.trim().chars().take(80).collect();
    if trimmed.is_empty() {
        "This device".to_string()
    } else {
        trimmed
    }
}

/// Attempts silent auto-join ONLY when:
/// 1. `meta.key_id` is `Some` (the account already has a sync key — never creates one silently),
/// 2. Either `key_slot` already holds the matching key OR this machine's vault device is approved
///    and can unseal the server's sealed key copy for `broker.device_id()`.
///
/// The caller must already have checked `sync_opt_out == false` and account ownership matching.
/// Returns `Ok(true)` if sync is now enabled with the matching key, or `Ok(false)` when this
/// machine must stay in `needsKey`.
pub fn try_auto_join_key(
    ctx: &SyncContext,
    meta: &SyncMeta,
    account_origin: &str,
    device_name: &str,
) -> Result<bool, SyncError> {
    let Some(current_key_id) = meta.key_id.as_deref() else {
        return Ok(false);
    };
    let state = ctx.state()?;
    let previous = state.config()?;
    // Auto-join requires a real vault device identity when unsealing a key copy.
    let vault_device_id = match ctx.broker.device_id() {
        Ok(id) if !id.is_empty() => id,
        _ => {
            // If we already hold the exact matching key in the local key slot and already have
            // a device_id, we can still rejoin cleanly; otherwise stay in `needsKey`.
            let has_local_key = ctx
                .key_slot
                .load(&meta.account_id)?
                .is_some_and(|key| key.key_id() == current_key_id);
            if !has_local_key || previous.device_id.is_empty() {
                return Ok(false);
            }
            previous.device_id.clone()
        }
    };

    let already_has_key = ctx
        .key_slot
        .load(&meta.account_id)?
        .is_some_and(|key| key.key_id() == current_key_id);

    if !already_has_key {
        let Some(change) = ctx.server.record(KEYS, &vault_device_id)? else {
            return Ok(false);
        };
        let Ok(bytes) = BASE64.decode(change.ciphertext.as_bytes()) else {
            return Ok(false);
        };
        let Ok(sealed) = serde_json::from_slice::<SealedSyncKey>(&bytes) else {
            return Ok(false);
        };
        if sealed.key_id != current_key_id {
            return Ok(false);
        }
        let key = match ctx.broker.unseal(&meta.account_id, &sealed) {
            Ok(key) => key,
            Err(_) => return Ok(false),
        };
        if key.key_id() != current_key_id {
            return Ok(false);
        }
        ctx.key_slot.store(&meta.account_id, &key)?;
    }

    if previous.account_id != meta.account_id || previous.key_id != current_key_id {
        state.forget_server()?;
    }
    let cursor = state.config()?.cursor;
    let name: String = device_name.trim().chars().take(80).collect();
    let name = if name.is_empty() {
        default_device_name()
    } else {
        name
    };
    let config = SyncConfig {
        enabled: true,
        account_id: meta.account_id.clone(),
        account_origin: account_origin.to_string(),
        key_id: current_key_id.to_string(),
        cursor,
        device_id: vault_device_id,
        device_name: name,
        last_sync_at: previous.last_sync_at,
    };
    state.set_config(&config)?;
    ctx.server
        .put_device(&config.device_id, &config.device_name)?;
    if let Some(shared) = &ctx.shared {
        let _ = shared.sync_key_id_or_reset(current_key_id)?;
    }
    Ok(true)
}

fn device_id(ctx: &SyncContext, existing: &SyncConfig) -> String {
    if !existing.device_id.is_empty() {
        return existing.device_id.clone();
    }
    // The vault device id is the identity other devices seal the key to. Without a reachable
    // vault the device still syncs under a local id; key sharing then waits for the vault.
    ctx.broker
        .device_id()
        .unwrap_or_else(|_| uuid::Uuid::new_v4().to_string())
}

/// Turns sync on for this device.
///
/// # Errors
/// [`SyncError`] from the server, the keystore or the state database.
pub fn enable(
    ctx: &SyncContext,
    device_name: &str,
    account_origin: &str,
) -> Result<EnableOutcome, SyncError> {
    let state = ctx.state()?;
    let previous = state.config()?;
    let meta = ctx.server.meta()?;
    let device_id = device_id(ctx, &previous);
    let name = device_name.trim().chars().take(80).collect::<String>();
    let name = if name.is_empty() {
        "This device".to_string()
    } else {
        name
    };
    if previous.account_id != meta.account_id
        || previous.key_id != meta.key_id.clone().unwrap_or_default()
    {
        state.forget_server()?;
    }
    let mut config = SyncConfig {
        enabled: true,
        account_id: meta.account_id.clone(),
        account_origin: account_origin.to_string(),
        key_id: String::new(),
        cursor: 0,
        device_id,
        device_name: name,
        last_sync_at: None,
    };
    let config_cursor = state.config()?.cursor;
    config.cursor = config_cursor;

    let Some(current) = meta.key_id.clone() else {
        let key = SyncKey::generate();
        match ctx.server.put_key(None, &key.key_id()) {
            Ok(_) => {}
            // Another device claimed the account first: join its key instead.
            Err(SyncError::KeyChanged) => return join(ctx, &state, config),
            Err(error) => return Err(error),
        }
        ctx.key_slot.store(&meta.account_id, &key)?;
        config.key_id = key.key_id();
        state.set_config(&config)?;
        if let Some(shared) = &ctx.shared {
            let _ = shared.sync_key_id_or_reset(&config.key_id)?;
        }
        ctx.server
            .put_device(&config.device_id, &config.device_name)?;
        return Ok(EnableOutcome::Created {
            recovery_secret: key.recovery_secret(),
        });
    };
    if let Some(key) = ctx.key_slot.load(&meta.account_id)? {
        if key.key_id() == current {
            config.key_id = current;
            state.set_config(&config)?;
            if let Some(shared) = &ctx.shared {
                let _ = shared.sync_key_id_or_reset(&config.key_id)?;
            }
            ctx.server
                .put_device(&config.device_id, &config.device_name)?;
            return Ok(EnableOutcome::Joined);
        }
    }
    join(ctx, &state, config)
}

fn join(
    ctx: &SyncContext,
    state: &super::state::SyncState,
    mut config: SyncConfig,
) -> Result<EnableOutcome, SyncError> {
    let meta = ctx.server.meta()?;
    let current = meta.key_id.clone().ok_or(SyncError::KeyChanged)?;
    config.key_id = current;
    state.set_config(&config)?;
    if let Some(shared) = &ctx.shared {
        let _ = shared.sync_key_id_or_reset(&config.key_id)?;
    }
    ctx.server
        .put_device(&config.device_id, &config.device_name)?;
    Ok(if try_sealed_copy(ctx)? {
        EnableOutcome::Joined
    } else {
        EnableOutcome::NeedsKey
    })
}

/// Looks for a copy of the key sealed to this device and stores it when it opens and matches
/// the account's key id. Returns whether this device now has the key.
///
/// # Errors
/// [`SyncError`] from the server, the vault or the keystore. A copy that does not open is not
/// an error: it is skipped and the device keeps waiting.
pub fn try_sealed_copy(ctx: &SyncContext) -> Result<bool, SyncError> {
    let state = ctx.state()?;
    let config = state.config()?;
    if !config.enabled || config.key_id.is_empty() {
        return Ok(false);
    }
    if ctx
        .key_slot
        .load(&config.account_id)?
        .is_some_and(|key| key.key_id() == config.key_id)
    {
        return Ok(true);
    }
    let Some(change) = ctx.server.record(KEYS, &config.device_id)? else {
        return Ok(false);
    };
    let Ok(bytes) = BASE64.decode(change.ciphertext.as_bytes()) else {
        return Ok(false);
    };
    let Ok(sealed) = serde_json::from_slice::<SealedSyncKey>(&bytes) else {
        return Ok(false);
    };
    if sealed.key_id != config.key_id {
        return Ok(false);
    }
    let key = match ctx.broker.unseal(&config.account_id, &sealed) {
        Ok(key) => key,
        Err(error) => {
            tracing::warn!(%error, "a sealed browser sync key did not open");
            return Ok(false);
        }
    };
    if key.key_id() != config.key_id {
        return Ok(false);
    }
    ctx.key_slot.store(&config.account_id, &key)?;
    Ok(true)
}

/// Uses the recovery secret on a device that has sync on but no key.
///
/// # Errors
/// [`SyncError::InvalidRecoverySecret`] for a malformed secret, and
/// [`SyncError::RecoveryMismatch`] when it is not the account's current key.
pub fn recover(ctx: &SyncContext, secret: &str) -> Result<(), SyncError> {
    let key =
        SyncKey::from_recovery_secret(secret).map_err(|_| SyncError::InvalidRecoverySecret)?;
    let state = ctx.state()?;
    let mut config = state.config()?;
    if !config.enabled {
        return Err(SyncError::Disabled);
    }
    let meta = ctx.server.meta()?;
    if meta.key_id.as_deref() != Some(key.key_id().as_str()) {
        return Err(SyncError::RecoveryMismatch);
    }
    ctx.key_slot.store(&meta.account_id, &key)?;
    if config.key_id != key.key_id() {
        state.forget_server()?;
        config = state.config()?;
        config.key_id = key.key_id();
        state.set_config(&config)?;
    }
    if let Some(shared) = &ctx.shared {
        let _ = shared.sync_key_id_or_reset(&key.key_id())?;
    }
    Ok(())
}

/// Replaces the account's key with a new one. Every record on the server is deleted and this
/// device starts uploading again; other devices stop with "key changed" until they get the new
/// key. Returns the new recovery secret.
///
/// # Errors
/// [`SyncError`] from the server, the keystore or the state database.
pub fn reset_key(ctx: &SyncContext) -> Result<String, SyncError> {
    let state = ctx.state()?;
    let mut config = state.config()?;
    if !config.enabled {
        return Err(SyncError::Disabled);
    }
    let meta = ctx.server.meta()?;

    // Pre-rotation revocation fence: before `put_key` atomically wipes all server records,
    // adopt any peer key rotation and pull/apply peer vault revocations under the old key
    // (failing closed on pull or key-adoption errors so revocations are never discarded).
    if let Some(shared) = &ctx.shared {
        if meta.key_id.is_some() && meta.key_id.as_deref() != Some(config.key_id.as_str()) {
            let _ = follow_key_change(ctx)?;
        }
        let old_key = ctx
            .key_slot
            .load(&meta.account_id)?
            .filter(|k| meta.key_id.as_deref() == Some(k.key_id().as_str()));
        if let Some(ref old_key) = old_key {
            shared.pull_and_apply_revocations(ctx.server.as_ref(), old_key)?;
        }
    }

    let key = SyncKey::generate();
    ctx.server.put_key(meta.key_id.as_deref(), &key.key_id())?;
    ctx.key_slot.store(&meta.account_id, &key)?;
    state.forget_server()?;
    config = SyncConfig {
        key_id: key.key_id(),
        cursor: 0,
        last_sync_at: None,
        ..state.config()?
    };
    state.set_config(&config)?;
    if let Some(shared) = &ctx.shared {
        let _ = shared.sync_key_id_or_reset(&config.key_id)?;
        // Publish our signed device intro (carrying all known revocations) under the new key
        // BEFORE any subsequent sync cycle seals and uploads `keys/{peer}`.
        shared.upload_device_intro(ctx.server.as_ref(), &key)?;
    }
    Ok(key.recovery_secret())
}

/// Shows the recovery secret again (the caller confirms the user first).
///
/// # Errors
/// [`SyncError::NeedsKey`] when this device has no key.
pub fn recovery_secret(ctx: &SyncContext) -> Result<String, SyncError> {
    let config = ctx.state()?.config()?;
    let key = ctx
        .key_slot
        .load(&config.account_id)?
        .ok_or(SyncError::NeedsKey)?;
    if key.key_id() != config.key_id {
        return Err(SyncError::NeedsKey);
    }
    Ok(key.recovery_secret())
}

/// Turns sync off on this device. With `delete_server_data` the whole account's sync data is
/// deleted (every device stops); otherwise only this device is removed from the list.
///
/// # Errors
/// [`SyncError`] from the server or the state database. Local data is never deleted.
pub fn disable(ctx: &SyncContext, delete_server_data: bool) -> Result<(), SyncError> {
    let state = ctx.state()?;
    let config = state.config()?;
    if delete_server_data {
        ctx.server.delete_all()?;
    } else if !config.device_id.is_empty() {
        ctx.server.delete_device(&config.device_id)?;
    }
    if !config.account_id.is_empty() {
        ctx.key_slot.delete(&config.account_id)?;
    }
    state.forget_server()?;
    state.set_config(&SyncConfig {
        enabled: false,
        key_id: String::new(),
        ..state.config()?
    })?;
    state.set_last_error(None)
}

/// After [`SyncError::KeyChanged`]: adopts the account's new key id and looks for a sealed copy
/// of the new key. When the account turned sync off entirely, sync turns off here too. Returns
/// whether this device has the current key again.
///
/// # Errors
/// [`SyncError::AccountChanged`] when the session now belongs to another account, or a
/// server, vault or storage failure.
pub fn follow_key_change(ctx: &SyncContext) -> Result<bool, SyncError> {
    let state = ctx.state()?;
    let config = state.config()?;
    if !config.enabled {
        return Ok(false);
    }
    let meta = ctx.server.meta()?;
    if meta.account_id != config.account_id {
        return Err(SyncError::AccountChanged);
    }
    match meta.key_id {
        None => {
            state.forget_server()?;
            state.set_config(&SyncConfig {
                enabled: false,
                key_id: String::new(),
                ..state.config()?
            })?;
            Ok(false)
        }
        Some(current) if current != config.key_id => {
            state.forget_server()?;
            state.set_config(&SyncConfig {
                key_id: current.clone(),
                ..state.config()?
            })?;
            if let Some(shared) = &ctx.shared {
                let _ = shared.sync_key_id_or_reset(&current)?;
            }
            ctx.server
                .put_device(&config.device_id, &config.device_name)?;
            try_sealed_copy(ctx)
        }
        Some(_) => try_sealed_copy(ctx),
    }
}
