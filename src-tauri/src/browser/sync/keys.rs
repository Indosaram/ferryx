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
use serde::Serialize;

use crate::vault::browser_sync_keys::SealedSyncKey;

use super::crypto::SyncKey;
use super::model::KEYS;
use super::state::SyncConfig;
use super::{SyncContext, SyncError};

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "outcome", rename_all = "camelCase")]
pub enum EnableOutcome {
    /// This device made the key. Show the recovery secret now; it is not shown again.
    Created { recovery_secret: String },
    /// This device got the key from another device's sealed copy, or already had it.
    Joined,
    /// Sync is on but this device has no key yet.
    NeedsKey,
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
                key_id: current,
                ..state.config()?
            })?;
            ctx.server
                .put_device(&config.device_id, &config.device_name)?;
            try_sealed_copy(ctx)
        }
        Some(_) => try_sealed_copy(ctx),
    }
}
