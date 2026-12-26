//! Desktop Tauri IPC wrappers for cloud-host management alongside the `ferryx-cloud-host` CLI
//! re-exports.

#[cfg(feature = "desktop")]
use serde_json::{json, Value};

pub use ferryx_cloud_host::cli::*;
#[cfg(feature = "desktop")]
use ferryx_cloud_host::{lifecycle, secrets, slots::SlotRegistry};

#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn cmd_cloud_host_list() -> Result<Vec<Value>, String> {
    let store = catalog_store()?;
    let catalog = store
        .load()
        .await
        .map_err(|error| format!("cannot read the cloud catalog: {error:?}"))?;
    Ok(catalog
        .rows
        .iter()
        .filter(|row| !row.is_tombstone())
        .map(|row| {
            json!({
                "name": row.name,
                "provider": row.provider,
                "sandboxId": row.sandbox_id,
                "state": row.state.to_string(),
                "transport": transport_token(row.transport),
                "slot": row.slot,
            })
        })
        .collect())
}

#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn cmd_cloud_host_providers() -> Result<Vec<secrets::ProviderStatus>, String> {
    // Settings shows what provisioning will actually find: the vault first, the file second.
    // A daemon that is not serving leaves the file as the only source.
    let op = json!({ "method": "cloud.provider_status", "params": {} });
    let daemon = crate::daemon::client::DaemonClient::new()
        .send_request(crate::daemon::protocol::DaemonRequest::VaultOwnerV1 { op })
        .await;
    match daemon {
        Ok(crate::daemon::protocol::DaemonResponse::VaultOwnerV1Ok { result }) => {
            serde_json::from_value(result).map_err(|error| error.to_string())
        }
        Ok(crate::daemon::protocol::DaemonResponse::Error { message, .. }) => Err(message),
        Ok(_) | Err(_) => ferryx_foundation::blocking::run_blocking(|| {
            Ok(crate::vault::cloud_secrets::provider_statuses_from_sources())
        })
        .await
        .map_err(|error| error.message),
    }
}

/// Writes one provider key where [`secrets::load_var`] will actually read it back.
///
/// Once a cloud-host item holds this provider, the vault value wins over the file, so writing the
/// file alone would save a key nothing reads. The vault branch therefore updates the item through
/// the owner op and leaves the file untouched; with no vault item yet, the file stays the live
/// location.
#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn cmd_cloud_host_set_secret(
    key: String,
    value: Option<String>,
) -> Result<Vec<secrets::ProviderStatus>, String> {
    let op = json!({
        "method": "cloud.set_secret",
        "params": { "key": key, "value": value },
    });
    let vault = crate::daemon::client::DaemonClient::new()
        .send_request(crate::daemon::protocol::DaemonRequest::VaultOwnerV1 { op })
        .await;
    match vault {
        // The daemon updated the vault item and answered with fresh statuses.
        Ok(crate::daemon::protocol::DaemonResponse::VaultOwnerV1Ok { result }) => {
            serde_json::from_value(result).map_err(|error| error.to_string())
        }
        // The daemon has no cloud-host item for this provider, so the plaintext file is still
        // the live location and this write belongs there. Every other failure is reported: a
        // silent fallback would recreate the divergence this migration exists to remove.
        Ok(crate::daemon::protocol::DaemonResponse::Error { message, code, .. })
            if code.as_deref() == Some(crate::vault::cloud_secrets::NO_VAULT_ITEM_CODE) =>
        {
            let _ = message;
            ferryx_foundation::blocking::run_blocking(move || {
                secrets::save_var(&key, value.as_deref())
                    .map_err(ferryx_foundation::ipc_error::IpcError::internal)?;
                Ok(secrets::provider_statuses())
            })
            .await
            .map_err(|error| error.message)
        }
        Ok(crate::daemon::protocol::DaemonResponse::Error { message, .. }) => Err(message),
        Ok(other) => Err(format!(
            "unexpected daemon response to a cloud secret write: {other:?}"
        )),
        Err(error) => Err(error.message),
    }
}

#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn cmd_cloud_host_delete(name: String) -> Result<(), String> {
    validate_name(&name)?;
    let registry = ferryx_foundation::blocking::run_blocking(|| Ok(registry_from_env()))
        .await
        .map_err(|error| error.message)?;
    let catalog = catalog_store()?;
    let slots = SlotRegistry::default_location().map_err(|error| error.to_string())?;
    let current = catalog
        .load()
        .await
        .map_err(|error| format!("cannot read the cloud catalog: {error:?}"))?;
    let row = current
        .row(&name)
        .cloned()
        .ok_or_else(|| format!("no cloud machine named {name} is in the catalog"))?;
    let provider = registry
        .get(&row.provider)
        .ok_or_else(|| format!("unknown provider: {}", row.provider))?;
    lifecycle::delete_with_reaper(provider.as_ref(), &name, &catalog, &slots)
        .await
        .map_err(|error| format!("{}: {error}", error.code()))?;
    Ok(())
}
