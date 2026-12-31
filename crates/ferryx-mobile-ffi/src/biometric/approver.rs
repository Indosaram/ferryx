//! The phone's vault approver key: signs an approval after a fresh biometric prompt.
//!
//! The Ed25519 seed is made here, kept in the biometric store and never returned. The machine sends
//! each approval as the exact text its digest covers. This module reads the prompt's wording from
//! that same text, so the webview cannot show one request in the prompt and have another signed.
//!
//! The signed bytes match `RemoteAttestation::preimage` in keyferryx-core.
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use ed25519_dalek::{Signer as _, SigningKey};
use rand::rngs::OsRng;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use uuid::Uuid;
use zeroize::Zeroizing;

use super::{on_store, BiometricError, BiometricSecretBackend, UnlockPrompt};

/// Entry holding the approver id (16 bytes) and seed (32 bytes). Not a user secret: the secret
/// commands refuse this name and leave it out of their list.
pub(super) const KEY_NAME: &str = "ferryx.vault-approver";
const REQUEST_DIGEST_DOMAIN: &[u8] = b"keyferryx-approval-request-digest-v1\0";
const ATTESTATION_DOMAIN: &[u8] = b"keyferryx-approval-attestation-v1\0";
const MAX_PROMPT_CHARS: usize = 160;

/// The public half the owner accepts on the machine.
#[derive(Serialize, uniffi::Record)]
#[serde(rename_all = "camelCase")]
pub struct ApproverIdentity {
    id: String,
    public_key: String,
}

/// Lets the same agent repeat the approved use.
#[derive(Clone, Copy, Deserialize, Serialize, uniffi::Record)]
#[serde(deny_unknown_fields)]
pub struct GrantLimits {
    ttl_seconds: i64,
    max_uses: u32,
}

/// Secret text from JavaScript, wiped when Rust is done with it.
type SecretText = Zeroizing<String>;

uniffi::custom_type!(Uuid, String, {
    remote,
    lower: |id| id.to_string(),
    try_lift: |id| Ok(Uuid::parse_str(&id)?),
});
uniffi::custom_type!(SecretText, String, {
    remote,
    lower: |text| text.to_string(),
    try_lift: |text| Ok(Zeroizing::new(text)),
});

/// What the user chose for one approval.
#[derive(Deserialize, uniffi::Record)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Decision {
    /// The approval exactly as the machine sent it.
    approval: String,
    #[serde(default)]
    #[uniffi(default = false)]
    interpreter_approved: bool,
    /// Lifetime of the lease in seconds; the machine's own default when absent.
    #[serde(default)]
    #[uniffi(default = None)]
    ttl: Option<i64>,
    #[serde(default)]
    #[uniffi(default = None)]
    grant: Option<GrantLimits>,
    /// The exact item text that answers a needed secret.
    #[serde(default)]
    #[uniffi(default = None)]
    item: Option<SecretText>,
    host_label: String,
}

/// Wire form of the broker's `RemoteAttestation`.
#[derive(Serialize, uniffi::Record)]
#[serde(rename_all = "camelCase")]
pub struct Attestation {
    approval_id: Uuid,
    request_digest: String,
    interpreter_approved: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    ttl: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    grant: Option<GrantLimits>,
    #[serde(skip_serializing_if = "Option::is_none")]
    item_digest: Option<String>,
    signer_device_id: String,
    signature: String,
}

fn create(backend: &dyn BiometricSecretBackend) -> Result<ApproverIdentity, BiometricError> {
    let id = Uuid::new_v4();
    let key = SigningKey::generate(&mut OsRng);
    let mut entry = Zeroizing::new(Vec::with_capacity(48));
    entry.extend_from_slice(id.as_bytes());
    entry.extend_from_slice(key.as_bytes());
    backend.save_secret(KEY_NAME, &entry)?;
    Ok(ApproverIdentity {
        id: id.to_string(),
        public_key: URL_SAFE_NO_PAD.encode(key.verifying_key().as_bytes()),
    })
}

/// Reads the id and the prompt wording out of the approval text.
fn read_approval(decision: &Decision) -> Result<(Uuid, String), BiometricError> {
    let approval: Value =
        serde_json::from_str(&decision.approval).map_err(|_| BiometricError::InvalidApproval)?;
    let text = |pointer: &str| approval.pointer(pointer).and_then(Value::as_str);
    let id = text("/id")
        .and_then(|id| Uuid::parse_str(id).ok())
        .ok_or(BiometricError::InvalidApproval)?;
    let principal = text("/principal").ok_or(BiometricError::InvalidApproval)?;
    let needs_item = text("/kind/kind") == Some("need");
    if needs_item != decision.item.is_some() {
        return Err(BiometricError::InvalidApproval);
    }
    let action = match text("/kind/kind") {
        Some("need") => format!(
            "register {} for {principal}",
            text("/kind/title").unwrap_or("a secret")
        ),
        Some("register_agent") => format!(
            "let {} use the vault",
            text("/kind/name").unwrap_or(principal)
        ),
        Some("list_items") => format!("let {principal} list the vault items"),
        Some("lease") => {
            let target = match text("/kind/purpose/kind") {
                Some("http") => approval
                    .pointer("/kind/purpose/host_allow")
                    .and_then(Value::as_array)
                    .map(|hosts| {
                        hosts
                            .iter()
                            .filter_map(Value::as_str)
                            .collect::<Vec<_>>()
                            .join(", ")
                    }),
                Some("browser_fill") => text("/kind/purpose/origin").map(str::to_string),
                Some("ssh_askpass") => text("/kind/purpose/host").map(str::to_string),
                Some("exec") => text("/kind/purpose/program_path").map(str::to_string),
                _ => None,
            }
            .ok_or(BiometricError::InvalidApproval)?;
            let repeat = decision.grant.map_or(String::new(), |limits| {
                format!(", up to {} times", limits.max_uses)
            });
            format!("let {principal} use a secret with {target}{repeat}")
        }
        _ => return Err(BiometricError::InvalidApproval),
    };
    let summary: String = format!("On {}: {action}", decision.host_label)
        .chars()
        .filter(|character| !character.is_control())
        .take(MAX_PROMPT_CHARS)
        .collect();
    Ok((id, summary))
}

fn sign(
    backend: &dyn BiometricSecretBackend,
    decision: &Decision,
) -> Result<Attestation, BiometricError> {
    let (approval_id, summary) = read_approval(decision)?;
    let request_digest = Sha256::new()
        .chain_update(REQUEST_DIGEST_DOMAIN)
        .chain_update(decision.approval.as_bytes())
        .finalize();
    let item_digest = decision
        .item
        .as_ref()
        .map(|item| Sha256::digest(item.as_bytes()));

    let entry = backend.read_for_sealing(
        KEY_NAME,
        &UnlockPrompt::ApproveVaultRequest { summary: &summary },
    )?;
    let (id, seed) = entry
        .split_at_checked(16)
        .ok_or(BiometricError::InvalidKey)?;
    let id = Uuid::from_slice(id)
        .map_err(|_| BiometricError::InvalidKey)?
        .to_string();
    let key = SigningKey::try_from(seed).map_err(|_| BiometricError::InvalidKey)?;

    let mut message = ATTESTATION_DOMAIN.to_vec();
    message.extend_from_slice(approval_id.as_bytes());
    message.extend_from_slice(&request_digest);
    message.push(u8::from(decision.interpreter_approved));
    match decision.ttl {
        None => message.push(0),
        Some(seconds) => {
            message.push(1);
            message.extend_from_slice(&seconds.to_be_bytes());
        }
    }
    if let Some(limits) = decision.grant {
        message.extend_from_slice(b"grant");
        message.extend_from_slice(&limits.ttl_seconds.to_be_bytes());
        message.extend_from_slice(&limits.max_uses.to_be_bytes());
    }
    if let Some(digest) = &item_digest {
        message.extend_from_slice(b"item");
        message.extend_from_slice(digest);
    }
    message.extend_from_slice(id.as_bytes());

    Ok(Attestation {
        approval_id,
        request_digest: URL_SAFE_NO_PAD.encode(request_digest),
        interpreter_approved: decision.interpreter_approved,
        ttl: decision.ttl,
        grant: decision.grant,
        item_digest: item_digest.map(|digest| URL_SAFE_NO_PAD.encode(digest)),
        signer_device_id: id,
        signature: URL_SAFE_NO_PAD.encode(key.sign(&message).to_bytes()),
    })
}

/// Makes a new approver key, replacing any earlier one, and returns its public half.
#[uniffi::export]
pub async fn vault_approver_create() -> Result<ApproverIdentity, BiometricError> {
    on_store(create).await
}

/// Signs one approval after a biometric prompt that names it.
#[uniffi::export]
pub async fn vault_approver_sign(decision: Decision) -> Result<Attestation, BiometricError> {
    on_store(move |backend| sign(backend, &decision)).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::{Signature, VerifyingKey};
    use std::sync::Mutex;

    #[derive(Default)]
    struct Store {
        entry: Mutex<Vec<u8>>,
        prompts: Mutex<Vec<String>>,
        refuse_unlock: bool,
    }

    impl BiometricSecretBackend for Store {
        fn list_names(&self) -> Result<Vec<String>, BiometricError> {
            Ok(vec![KEY_NAME.to_string()])
        }

        fn save_secret(&self, _name: &str, value: &[u8]) -> Result<(), BiometricError> {
            *self.entry.lock().unwrap() = value.to_vec();
            Ok(())
        }

        fn delete_secret(&self, _name: &str) -> Result<(), BiometricError> {
            Ok(())
        }

        fn read_for_sealing(
            &self,
            _name: &str,
            prompt: &UnlockPrompt<'_>,
        ) -> Result<Zeroizing<Vec<u8>>, BiometricError> {
            self.prompts.lock().unwrap().push(prompt.reason());
            if self.refuse_unlock {
                return Err(BiometricError::UserCancelled);
            }
            Ok(Zeroizing::new(self.entry.lock().unwrap().clone()))
        }
    }

    const LEASE: &str = r#"{"id":"6f2c1b3a-0d4e-4f5a-8b6c-7d8e9fa0b1c2","kind":{"kind":"lease","item_id":"i","purpose":{"kind":"http","host_allow":["api.github.com"],"header_name":"Authorization"},"reason":"deploy"},"principal":"codex:1"}"#;

    fn decision(approval: &str) -> Decision {
        Decision {
            approval: approval.to_string(),
            interpreter_approved: false,
            ttl: None,
            grant: None,
            item: None,
            host_label: "studio".to_string(),
        }
    }

    #[test]
    fn a_signature_covers_the_request_and_its_limits_and_the_prompt_names_them() {
        let store = Store::default();
        let identity = create(&store).unwrap();
        let mut request = decision(LEASE);
        request.ttl = Some(900);
        request.grant = Some(GrantLimits {
            ttl_seconds: 3600,
            max_uses: 5,
        });
        let signed = sign(&store, &request).unwrap();

        let mut expected = ATTESTATION_DOMAIN.to_vec();
        expected.extend_from_slice(signed.approval_id.as_bytes());
        expected.extend_from_slice(&Sha256::digest(
            [REQUEST_DIGEST_DOMAIN, LEASE.as_bytes()].concat(),
        ));
        expected.extend_from_slice(&[0, 1]);
        expected.extend_from_slice(&900i64.to_be_bytes());
        expected.extend_from_slice(b"grant");
        expected.extend_from_slice(&3600i64.to_be_bytes());
        expected.extend_from_slice(&5u32.to_be_bytes());
        expected.extend_from_slice(identity.id.as_bytes());
        let public: [u8; 32] = URL_SAFE_NO_PAD
            .decode(&identity.public_key)
            .unwrap()
            .try_into()
            .unwrap();
        let signature =
            Signature::from_slice(&URL_SAFE_NO_PAD.decode(&signed.signature).unwrap()).unwrap();
        VerifyingKey::from_bytes(&public)
            .unwrap()
            .verify_strict(&expected, &signature)
            .unwrap();
        assert_eq!(
            store.prompts.lock().unwrap().as_slice(),
            ["On studio: let codex:1 use a secret with api.github.com, up to 5 times"]
        );
    }

    #[test]
    fn a_request_the_prompt_cannot_describe_is_never_signed() {
        let store = Store::default();
        create(&store).unwrap();
        let unknown = LEASE.replace("\"lease\"", "\"other\"");
        assert_eq!(
            sign(&store, &decision(&unknown)).err(),
            Some(BiometricError::InvalidApproval)
        );
        let mut with_item = decision(LEASE);
        with_item.item = Some(Zeroizing::new("{}".to_string()));
        assert_eq!(
            sign(&store, &with_item).err(),
            Some(BiometricError::InvalidApproval)
        );
        assert!(store.prompts.lock().unwrap().is_empty());
    }

    #[test]
    fn tampered_approval_text_changes_the_digest() {
        let store = Store::default();
        create(&store).unwrap();
        let original = sign(&store, &decision(LEASE)).unwrap();
        let tampered_text = LEASE.replace("api.github.com", "evil.example.com");
        let tampered = sign(&store, &decision(&tampered_text)).unwrap();
        assert_ne!(original.request_digest, tampered.request_digest);
    }

    #[test]
    fn refused_biometric_prompt_signs_nothing() {
        let mut store = Store::default();
        create(&store).unwrap();
        store.refuse_unlock = true;
        assert_eq!(
            sign(&store, &decision(LEASE)).err(),
            Some(BiometricError::UserCancelled)
        );
        assert_eq!(store.prompts.lock().unwrap().len(), 1);
    }

    #[test]
    fn generic_secret_commands_refuse_and_do_not_list_approver_entry() {
        assert!(!super::super::valid_secret_name(KEY_NAME));
        let store = Store::default();
        create(&store).unwrap();
        let listed: Vec<String> = store
            .list_names()
            .unwrap()
            .into_iter()
            .filter(|name| super::super::valid_secret_name(name))
            .collect();
        assert!(listed.is_empty());
    }

    #[test]
    fn malformed_approval_text_yields_invalid_approval() {
        let store = Store::default();
        create(&store).unwrap();
        assert_eq!(
            sign(&store, &decision("not-json")).err(),
            Some(BiometricError::InvalidApproval)
        );
        assert_eq!(
            sign(&store, &decision("{}")).err(),
            Some(BiometricError::InvalidApproval)
        );
        assert!(store.prompts.lock().unwrap().is_empty());
    }
}
