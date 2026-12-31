//! Commands over [`ferryx_mobile_ffi::biometric`]: the on-device secret store, and the vault
//! approver in [`approver`]. The webview only ever receives the sealed envelope.

use ferryx_mobile_ffi::biometric::{
    self as core, CommandError, SealedSecretEnvelope, SecretRequest,
};

/// The names of the secrets saved on this device. Never their values.
#[tauri::command]
pub async fn secret_list_names() -> Result<Vec<String>, CommandError> {
    Ok(core::secret_list_names().await?)
}

#[tauri::command]
pub async fn secret_save(name: String, value: String) -> Result<(), CommandError> {
    Ok(core::secret_save(name, value).await?)
}

#[tauri::command]
pub async fn secret_delete(name: String) -> Result<(), CommandError> {
    Ok(core::secret_delete(name).await?)
}

/// Unlocks `secret_name` and returns it sealed for the asking CLI. The plaintext stays in Rust.
#[tauri::command]
pub async fn secret_approve_and_seal(
    item_id: String,
    secret_name: String,
    recipient_ephemeral_pubkey_b64: String,
    pinned_machine_attach_pubkey_b64: String,
    host_label: Option<String>,
) -> Result<SealedSecretEnvelope, CommandError> {
    let request = SecretRequest {
        item_id,
        secret_name,
        recipient_ephemeral_pubkey_b64,
        pinned_machine_attach_pubkey_b64,
        host_label,
    };
    Ok(core::secret_approve_and_seal(request).await?)
}

pub mod approver {
    use ferryx_mobile_ffi::biometric::approver::{
        self as core, ApproverIdentity, Attestation, Decision,
    };
    use ferryx_mobile_ffi::biometric::CommandError;

    /// Makes a new approver key, replacing any earlier one, and returns its public half.
    #[tauri::command]
    pub async fn vault_approver_create() -> Result<ApproverIdentity, CommandError> {
        Ok(core::vault_approver_create().await?)
    }

    /// Signs one approval after a biometric prompt that names it.
    #[tauri::command]
    pub async fn vault_approver_sign(decision: Decision) -> Result<Attestation, CommandError> {
        Ok(core::vault_approver_sign(decision).await?)
    }
}
