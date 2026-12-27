//! On-device secret store unlocked by biometrics, and the native half of the sealed secret
//! hand-off.
//!
//! A secret is saved once on the phone (Keychain with `kSecAccessControlBiometryCurrentSet` on
//! iOS, a `BiometricPrompt`-gated Keystore key on Android). When an agent asks for it, the phone
//! unlocks it with a fresh biometric prompt and seals it right here in Rust, so the plaintext never
//! crosses the Tauri IPC bridge into the webview: `secret_approve_and_seal` returns only the
//! [`SealedSecretEnvelope`]. Platforms without a biometric store refuse with
//! `BIOMETRIC_UNAVAILABLE`; nothing ever falls back to a plain file.
//!
//! The sealing is byte-identical to `src-tauri/src/agent_control/secret_seal.rs` and
//! `ui/src/remote/secretSeal.ts` and is pinned by the same golden vector:
//! `aad = "ferryx-secret-v1\0" || machine_attach_pubkey || u32_be(len) || item_id || u32_be(len) ||
//! secret_name`, `prk = HMAC-SHA256(SHA-256(aad), X25519(e, R))`,
//! `okm = HMAC-SHA256(prk, "ferryx-secret-seal-v1" || 0x01)`, XChaCha20-Poly1305 over a 24-byte
//! CSPRNG nonce. No type here implements `Debug`.
use base64::{engine::general_purpose::STANDARD, Engine as _};
use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{Key, XChaCha20Poly1305, XNonce};
use hmac::{Hmac, Mac};
use rand::rngs::OsRng;
use rand::RngCore;
use serde::Serialize;
use sha2::{Digest, Sha256};
use x25519_dalek::{PublicKey, StaticSecret};
use zeroize::{Zeroize, Zeroizing};

#[cfg(target_os = "android")]
mod android;
pub mod approver;
#[cfg(target_os = "ios")]
mod ios;
#[cfg(not(any(target_os = "ios", target_os = "android")))]
mod unsupported;

const SEAL_VERSION: u8 = 1;
const HKDF_INFO_T1: &[u8] = b"ferryx-secret-seal-v1\x01";
const NONCE_LEN: usize = 24;
const MAX_SECRET_BYTES: usize = 8 * 1024;

/// A typed refusal. Its `code` is what the webview branches on; no variant carries secret bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BiometricError {
    Unavailable,
    UserCancelled,
    BiometryLocked,
    NotFound,
    InvalidName,
    InvalidValue,
    InvalidKey,
    InvalidApproval,
    LowOrderPoint,
    StoreFailed,
}

impl BiometricError {
    pub fn code(self) -> &'static str {
        match self {
            Self::Unavailable => "BIOMETRIC_UNAVAILABLE",
            Self::UserCancelled => "USER_CANCELLED",
            Self::BiometryLocked => "BIOMETRY_LOCKED",
            Self::NotFound => "SECRET_NOT_FOUND",
            Self::InvalidName => "INVALID_SECRET_NAME",
            Self::InvalidValue => "INVALID_SECRET_VALUE",
            Self::InvalidKey => "INVALID_KEY",
            Self::InvalidApproval => "INVALID_APPROVAL",
            Self::LowOrderPoint => "LOW_ORDER_POINT",
            Self::StoreFailed => "SECRET_STORE_FAILED",
        }
    }

    fn message(self) -> &'static str {
        match self {
            Self::Unavailable => {
                "This device has no biometric secret store; secrets are never kept without one."
            }
            Self::UserCancelled => "Biometric approval was cancelled.",
            Self::BiometryLocked => {
                "Biometrics are locked. Unlock the device with its passcode and try again."
            }
            Self::NotFound => "No secret with this name is saved on this device.",
            Self::InvalidName => {
                "Secret names are 1-200 characters of A-Z, a-z, 0-9, '_', '-' or '.'."
            }
            Self::InvalidValue => "The secret value must be 1 to 8192 bytes.",
            Self::InvalidKey => "The request carries a malformed key.",
            Self::InvalidApproval => "This vault request cannot be approved from this app.",
            Self::LowOrderPoint => "The request carries an unsafe key and was refused.",
            Self::StoreFailed => "The device secret store failed.",
        }
    }
}

/// The structured error every biometric command rejects with: `{ code, message }`.
#[derive(Debug, Serialize)]
pub struct CommandError {
    code: &'static str,
    message: &'static str,
}

impl From<BiometricError> for CommandError {
    fn from(error: BiometricError) -> Self {
        Self {
            code: error.code(),
            message: error.message(),
        }
    }
}

/// What the unlock prompt says the user is agreeing to.
pub enum UnlockPrompt<'a> {
    /// Sharing a saved secret with the machine asking for it.
    ShareSecret {
        secret_name: &'a str,
        host_label: &'a str,
    },
    /// Signing the described vault approval.
    ApproveVaultRequest { summary: &'a str },
}

impl UnlockPrompt<'_> {
    #[cfg_attr(
        not(any(target_os = "ios", target_os = "android", test)),
        allow(dead_code)
    )]
    pub fn reason(&self) -> String {
        match self {
            Self::ShareSecret {
                secret_name,
                host_label,
            } => format!("Share {secret_name} with {host_label}"),
            Self::ApproveVaultRequest { summary } => (*summary).to_string(),
        }
    }
}

/// A platform secret store. `read_for_sealing` always shows a fresh biometric prompt and hands
/// the plaintext back only in a zeroizing buffer, which the caller seals and drops at once.
pub trait BiometricSecretBackend: Send + Sync {
    fn list_names(&self) -> Result<Vec<String>, BiometricError>;
    fn save_secret(&self, name: &str, value: &[u8]) -> Result<(), BiometricError>;
    fn delete_secret(&self, name: &str) -> Result<(), BiometricError>;
    fn read_for_sealing(
        &self,
        name: &str,
        prompt: &UnlockPrompt<'_>,
    ) -> Result<Zeroizing<Vec<u8>>, BiometricError>;
}

/// The only thing `secret_approve_and_seal` returns to the webview. Field names match the
/// desktop inbox's `SealedSecretEnvelope` exactly.
#[derive(Clone, Serialize)]
pub struct SealedSecretEnvelope {
    pub version: u8,
    pub sender_ephemeral_pubkey_b64: String,
    pub nonce_b64: String,
    pub ciphertext_b64: String,
    pub aad_sha256: String,
}

pub fn valid_secret_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 200
        && name != approver::KEY_NAME
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'))
}

fn decode_key_b64(value: &str) -> Result<[u8; 32], BiometricError> {
    STANDARD
        .decode(value.trim())
        .ok()
        .and_then(|bytes| <[u8; 32]>::try_from(bytes.as_slice()).ok())
        .ok_or(BiometricError::InvalidKey)
}

fn canonical_secret_aad(
    machine_attach_pubkey: &[u8; 32],
    item_id: &str,
    secret_name: &str,
) -> Vec<u8> {
    let mut aad = b"ferryx-secret-v1\0".to_vec();
    aad.extend_from_slice(machine_attach_pubkey);
    for value in [item_id, secret_name] {
        aad.extend_from_slice(&(value.len() as u32).to_be_bytes());
        aad.extend_from_slice(value.as_bytes());
    }
    aad
}

fn hmac_sha256(key: &[u8], message: &[u8]) -> Zeroizing<[u8; 32]> {
    let mut mac =
        <Hmac<Sha256> as Mac>::new_from_slice(key).expect("HMAC accepts a key of any length");
    mac.update(message);
    let mut tag = mac.finalize().into_bytes();
    let mut out = Zeroizing::new([0u8; 32]);
    out.copy_from_slice(&tag);
    tag.as_mut_slice().zeroize();
    out
}

/// Everything a seal needs except the plaintext, built (and the recipient key checked) before
/// the biometric prompt, so a malformed or low-order request never unlocks anything.
struct Sealer {
    sender_public: [u8; 32],
    key: Zeroizing<[u8; 32]>,
    nonce: [u8; NONCE_LEN],
    aad: Vec<u8>,
}

impl Sealer {
    fn with(
        sender: StaticSecret,
        nonce: [u8; NONCE_LEN],
        machine_attach_pubkey: &[u8; 32],
        item_id: &str,
        secret_name: &str,
        recipient_public: &[u8; 32],
    ) -> Result<Self, BiometricError> {
        let sender_public = *PublicKey::from(&sender).as_bytes();
        let shared = sender.diffie_hellman(&PublicKey::from(*recipient_public));
        drop(sender);
        if !shared.was_contributory() {
            return Err(BiometricError::LowOrderPoint);
        }
        let aad = canonical_secret_aad(machine_attach_pubkey, item_id, secret_name);
        let prk = hmac_sha256(&Sha256::digest(&aad), shared.as_bytes());
        drop(shared);
        let key = hmac_sha256(prk.as_ref(), HKDF_INFO_T1);
        Ok(Self {
            sender_public,
            key,
            nonce,
            aad,
        })
    }

    fn new(
        machine_attach_pubkey: &[u8; 32],
        item_id: &str,
        secret_name: &str,
        recipient_public: &[u8; 32],
    ) -> Result<Self, BiometricError> {
        let mut nonce = [0u8; NONCE_LEN];
        OsRng.fill_bytes(&mut nonce);
        Self::with(
            StaticSecret::random_from_rng(OsRng),
            nonce,
            machine_attach_pubkey,
            item_id,
            secret_name,
            recipient_public,
        )
    }

    fn seal(self, plaintext: &[u8]) -> Result<SealedSecretEnvelope, BiometricError> {
        let ciphertext = XChaCha20Poly1305::new(Key::from_slice(self.key.as_ref()))
            .encrypt(
                XNonce::from_slice(&self.nonce),
                Payload {
                    msg: plaintext,
                    aad: &self.aad,
                },
            )
            .map_err(|_| BiometricError::StoreFailed)?;
        Ok(SealedSecretEnvelope {
            version: SEAL_VERSION,
            sender_ephemeral_pubkey_b64: STANDARD.encode(self.sender_public),
            nonce_b64: STANDARD.encode(self.nonce),
            ciphertext_b64: STANDARD.encode(ciphertext),
            aad_sha256: format!("{:x}", Sha256::digest(&self.aad)),
        })
    }
}

/// One `secret_approve_and_seal` call, validated before any prompt.
pub struct SealRequest<'a> {
    pub item_id: &'a str,
    pub secret_name: &'a str,
    pub recipient_ephemeral_pubkey_b64: &'a str,
    pub pinned_machine_attach_pubkey_b64: &'a str,
    pub host_label: &'a str,
}

/// Unlocks one secret with a fresh biometric prompt and seals it before returning.
pub fn approve_and_seal(
    backend: &dyn BiometricSecretBackend,
    request: &SealRequest<'_>,
) -> Result<SealedSecretEnvelope, BiometricError> {
    if !valid_secret_name(request.secret_name) {
        return Err(BiometricError::InvalidName);
    }
    if request.item_id.is_empty() || request.item_id.len() > 512 {
        return Err(BiometricError::InvalidKey);
    }
    let recipient = decode_key_b64(request.recipient_ephemeral_pubkey_b64)?;
    let machine = decode_key_b64(request.pinned_machine_attach_pubkey_b64)?;
    let sealer = Sealer::new(&machine, request.item_id, request.secret_name, &recipient)?;
    let prompt = UnlockPrompt::ShareSecret {
        secret_name: request.secret_name,
        host_label: request.host_label,
    };
    let plaintext = backend.read_for_sealing(request.secret_name, &prompt)?;
    sealer.seal(&plaintext)
}

fn save(
    backend: &dyn BiometricSecretBackend,
    name: &str,
    value: &[u8],
) -> Result<(), BiometricError> {
    if !valid_secret_name(name) {
        return Err(BiometricError::InvalidName);
    }
    if value.is_empty() || value.len() > MAX_SECRET_BYTES {
        return Err(BiometricError::InvalidValue);
    }
    backend.save_secret(name, value)
}

fn platform_backend() -> &'static dyn BiometricSecretBackend {
    #[cfg(target_os = "ios")]
    return &ios::KeychainBackend;
    #[cfg(target_os = "android")]
    return &android::KeystoreBackend;
    #[cfg(not(any(target_os = "ios", target_os = "android")))]
    return &unsupported::UnsupportedBackend;
}

async fn on_store<T: Send + 'static>(
    work: impl FnOnce(&'static dyn BiometricSecretBackend) -> Result<T, BiometricError> + Send + 'static,
) -> Result<T, CommandError> {
    tauri::async_runtime::spawn_blocking(move || work(platform_backend()))
        .await
        .map_err(|_| CommandError::from(BiometricError::StoreFailed))?
        .map_err(CommandError::from)
}

/// The names of the secrets saved on this device. Never their values.
#[tauri::command]
pub async fn secret_list_names() -> Result<Vec<String>, CommandError> {
    on_store(|backend| {
        let mut names = backend.list_names()?;
        names.retain(|name| name != approver::KEY_NAME);
        Ok(names)
    })
    .await
}

#[tauri::command]
pub async fn secret_save(name: String, value: String) -> Result<(), CommandError> {
    let value = Zeroizing::new(value);
    on_store(move |backend| save(backend, &name, value.as_bytes())).await
}

#[tauri::command]
pub async fn secret_delete(name: String) -> Result<(), CommandError> {
    on_store(move |backend| {
        if !valid_secret_name(&name) {
            return Err(BiometricError::InvalidName);
        }
        backend.delete_secret(&name)
    })
    .await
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
    on_store(move |backend| {
        approve_and_seal(
            backend,
            &SealRequest {
                item_id: &item_id,
                secret_name: &secret_name,
                recipient_ephemeral_pubkey_b64: &recipient_ephemeral_pubkey_b64,
                pinned_machine_attach_pubkey_b64: &pinned_machine_attach_pubkey_b64,
                host_label: host_label.as_deref().unwrap_or("your computer"),
            },
        )
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex;

    // The shared golden vector (see `src-tauri/src/agent_control/secret_seal.rs`).
    const MACHINE_ATTACH_PUBKEY_B64: &str = "AQIDBAUGBwgJCgsMDQ4PEBESExQVFhcYGRobHB0eHyA=";
    const ITEM_ID: &str = "inbox-item-0001";
    const SECRET_NAME: &str = "GITHUB_TOKEN";
    const RECIPIENT_SECRET_HEX: &str =
        "77076d0a7318a57d3c16c17251b26645df4c2f87ebc0992ab177fba51db92c2a";
    const RECIPIENT_PUBLIC_B64: &str = "hSDwCYkwp1R0i33ctD73Wg2/Og0mOBr066SpjqqbTmo=";
    const SENDER_SECRET_HEX: &str =
        "5dab087e624a8a4b79e17f8b83800ee66f3bb1292618b6fd1c2f8b27ff88e0eb";
    const SENDER_PUBLIC_B64: &str = "3p7bfXt9wbTTW2HC7OQ1Nz+DQ8hbeGdNrfx+FG+IK08=";
    const NONCE_B64: &str = "AAECAwQFBgcICQoLDA0ODxAREhMUFRYX";
    const PLAINTEXT: &str = "ferryx-golden-secret-value";
    const AAD_SHA256: &str = "ca79db953dab9803f17c6ca26274d50ffaaac7371fbaf356862d6d83325957a0";
    const CIPHERTEXT_B64: &str = "CTut8gFw0zeLQmLhnCPV8wQ8eLJDbVEwoG+djVhM/+4mLDWrfUDWzy9H";

    fn hex32(hex: &str) -> [u8; 32] {
        let bytes: Vec<u8> = (0..hex.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap())
            .collect();
        bytes.try_into().unwrap()
    }

    /// The asking CLI's half, for tests only: opens an envelope with the recipient secret.
    fn open(
        envelope: &SealedSecretEnvelope,
        machine: &[u8; 32],
        item_id: &str,
        name: &str,
        recipient: [u8; 32],
    ) -> Option<Vec<u8>> {
        let sender = decode_key_b64(&envelope.sender_ephemeral_pubkey_b64).ok()?;
        let shared = StaticSecret::from(recipient).diffie_hellman(&PublicKey::from(sender));
        let aad = canonical_secret_aad(machine, item_id, name);
        let prk = hmac_sha256(&Sha256::digest(&aad), shared.as_bytes());
        let key = hmac_sha256(prk.as_ref(), HKDF_INFO_T1);
        let nonce = STANDARD.decode(&envelope.nonce_b64).ok()?;
        let ciphertext = STANDARD.decode(&envelope.ciphertext_b64).ok()?;
        XChaCha20Poly1305::new(Key::from_slice(key.as_ref()))
            .decrypt(
                XNonce::from_slice(&nonce),
                Payload {
                    msg: &ciphertext,
                    aad: &aad,
                },
            )
            .ok()
    }

    enum Outcome {
        Approve,
        Cancel,
        Locked,
    }

    struct MockBackend {
        outcome: Outcome,
        secrets: Mutex<BTreeMap<String, Vec<u8>>>,
        prompts: AtomicUsize,
        reasons: Mutex<Vec<String>>,
    }

    impl MockBackend {
        fn new(outcome: Outcome) -> Self {
            let secrets =
                BTreeMap::from([(SECRET_NAME.to_string(), PLAINTEXT.as_bytes().to_vec())]);
            Self {
                outcome,
                secrets: Mutex::new(secrets),
                prompts: AtomicUsize::new(0),
                reasons: Mutex::new(Vec::new()),
            }
        }
    }

    impl BiometricSecretBackend for MockBackend {
        fn list_names(&self) -> Result<Vec<String>, BiometricError> {
            Ok(self.secrets.lock().unwrap().keys().cloned().collect())
        }

        fn save_secret(&self, name: &str, value: &[u8]) -> Result<(), BiometricError> {
            self.secrets
                .lock()
                .unwrap()
                .insert(name.into(), value.to_vec());
            Ok(())
        }

        fn delete_secret(&self, name: &str) -> Result<(), BiometricError> {
            self.secrets
                .lock()
                .unwrap()
                .remove(name)
                .map(|_| ())
                .ok_or(BiometricError::NotFound)
        }

        fn read_for_sealing(
            &self,
            name: &str,
            prompt: &UnlockPrompt<'_>,
        ) -> Result<Zeroizing<Vec<u8>>, BiometricError> {
            self.prompts.fetch_add(1, Ordering::SeqCst);
            self.reasons.lock().unwrap().push(prompt.reason());
            match self.outcome {
                Outcome::Cancel => return Err(BiometricError::UserCancelled),
                Outcome::Locked => return Err(BiometricError::BiometryLocked),
                Outcome::Approve => {}
            }
            self.secrets
                .lock()
                .unwrap()
                .get(name)
                .cloned()
                .map(Zeroizing::new)
                .ok_or(BiometricError::NotFound)
        }
    }

    fn request<'a>(name: &'a str, recipient: &'a str) -> SealRequest<'a> {
        SealRequest {
            item_id: ITEM_ID,
            secret_name: name,
            recipient_ephemeral_pubkey_b64: recipient,
            pinned_machine_attach_pubkey_b64: MACHINE_ATTACH_PUBKEY_B64,
            host_label: "build-box",
        }
    }

    #[test]
    fn the_golden_vector_seals_byte_for_byte() {
        let nonce: [u8; NONCE_LEN] = STANDARD.decode(NONCE_B64).unwrap().try_into().unwrap();
        let machine = decode_key_b64(MACHINE_ATTACH_PUBKEY_B64).unwrap();
        let recipient = decode_key_b64(RECIPIENT_PUBLIC_B64).unwrap();
        assert_eq!(
            *PublicKey::from(&StaticSecret::from(hex32(RECIPIENT_SECRET_HEX))).as_bytes(),
            recipient
        );
        let envelope = Sealer::with(
            StaticSecret::from(hex32(SENDER_SECRET_HEX)),
            nonce,
            &machine,
            ITEM_ID,
            SECRET_NAME,
            &recipient,
        )
        .unwrap()
        .seal(PLAINTEXT.as_bytes())
        .unwrap();
        assert_eq!(envelope.sender_ephemeral_pubkey_b64, SENDER_PUBLIC_B64);
        assert_eq!(envelope.nonce_b64, NONCE_B64);
        assert_eq!(envelope.ciphertext_b64, CIPHERTEXT_B64);
        assert_eq!(envelope.aad_sha256, AAD_SHA256);
    }

    #[test]
    fn approval_seals_inside_rust_and_returns_only_ciphertext_fields() {
        let backend = MockBackend::new(Outcome::Approve);
        let envelope = approve_and_seal(&backend, &request(SECRET_NAME, RECIPIENT_PUBLIC_B64))
            .expect("approved");
        let wire = serde_json::to_value(&envelope).unwrap();
        let mut keys: Vec<&str> = wire
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            [
                "aad_sha256",
                "ciphertext_b64",
                "nonce_b64",
                "sender_ephemeral_pubkey_b64",
                "version"
            ]
        );
        assert!(
            !wire.to_string().contains(PLAINTEXT),
            "no plaintext on the IPC bridge"
        );
        let machine = decode_key_b64(MACHINE_ATTACH_PUBKEY_B64).unwrap();
        let opened = open(
            &envelope,
            &machine,
            ITEM_ID,
            SECRET_NAME,
            hex32(RECIPIENT_SECRET_HEX),
        )
        .expect("opens");
        assert_eq!(opened, PLAINTEXT.as_bytes());
        assert_eq!(
            open(
                &envelope,
                &machine,
                "inbox-item-0002",
                SECRET_NAME,
                hex32(RECIPIENT_SECRET_HEX)
            ),
            None
        );
        assert_eq!(
            backend.reasons.lock().unwrap().as_slice(),
            ["Share GITHUB_TOKEN with build-box"]
        );
    }

    #[test]
    fn cancel_locked_and_missing_release_no_ciphertext() {
        for (outcome, expected) in [
            (Outcome::Cancel, BiometricError::UserCancelled),
            (Outcome::Locked, BiometricError::BiometryLocked),
        ] {
            let backend = MockBackend::new(outcome);
            assert_eq!(
                approve_and_seal(&backend, &request(SECRET_NAME, RECIPIENT_PUBLIC_B64)).err(),
                Some(expected)
            );
        }
        let backend = MockBackend::new(Outcome::Approve);
        assert_eq!(
            approve_and_seal(&backend, &request("MISSING", RECIPIENT_PUBLIC_B64)).err(),
            Some(BiometricError::NotFound)
        );
    }

    #[test]
    fn a_bad_request_is_refused_before_any_prompt() {
        let backend = MockBackend::new(Outcome::Approve);
        let zero = STANDARD.encode([0u8; 32]);
        assert_eq!(
            approve_and_seal(&backend, &request(SECRET_NAME, &zero)).err(),
            Some(BiometricError::LowOrderPoint)
        );
        assert_eq!(
            approve_and_seal(&backend, &request(SECRET_NAME, "AQID")).err(),
            Some(BiometricError::InvalidKey)
        );
        assert_eq!(
            approve_and_seal(&backend, &request("bad name", RECIPIENT_PUBLIC_B64)).err(),
            Some(BiometricError::InvalidName)
        );
        assert_eq!(
            backend.prompts.load(Ordering::SeqCst),
            0,
            "nothing was unlocked"
        );
    }

    #[test]
    fn provisioning_validates_names_and_values_and_lists_names_only() {
        let backend = MockBackend::new(Outcome::Approve);
        assert_eq!(save(&backend, "NPM_TOKEN", b"v").err(), None);
        assert_eq!(
            save(&backend, "../x", b"v").err(),
            Some(BiometricError::InvalidName)
        );
        assert_eq!(
            save(&backend, "EMPTY", b"").err(),
            Some(BiometricError::InvalidValue)
        );
        assert_eq!(
            save(&backend, "BIG", &vec![b'a'; MAX_SECRET_BYTES + 1]).err(),
            Some(BiometricError::InvalidValue)
        );
        assert_eq!(
            backend.list_names().unwrap(),
            vec!["GITHUB_TOKEN".to_string(), "NPM_TOKEN".to_string()]
        );
        assert_eq!(backend.delete_secret("NPM_TOKEN"), Ok(()));
        assert_eq!(
            backend.delete_secret("NPM_TOKEN"),
            Err(BiometricError::NotFound)
        );
    }

    #[test]
    fn errors_serialize_as_code_and_message() {
        let wire = serde_json::to_value(CommandError::from(BiometricError::Unavailable)).unwrap();
        assert_eq!(wire["code"], "BIOMETRIC_UNAVAILABLE");
        assert!(wire["message"].is_string());
    }

    #[cfg(not(any(target_os = "ios", target_os = "android")))]
    #[test]
    fn a_host_without_biometrics_refuses_every_operation() {
        let backend = platform_backend();
        let prompt = UnlockPrompt::ShareSecret {
            secret_name: "A",
            host_label: "h",
        };
        assert_eq!(
            backend.list_names().err(),
            Some(BiometricError::Unavailable)
        );
        assert_eq!(
            backend.save_secret("A", b"v").err(),
            Some(BiometricError::Unavailable)
        );
        assert_eq!(
            backend.delete_secret("A").err(),
            Some(BiometricError::Unavailable)
        );
        assert_eq!(
            backend.read_for_sealing("A", &prompt).err(),
            Some(BiometricError::Unavailable)
        );
        assert_eq!(
            approve_and_seal(backend, &request(SECRET_NAME, RECIPIENT_PUBLIC_B64)).err(),
            Some(BiometricError::Unavailable)
        );
    }
}
