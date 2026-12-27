//! Mobile decoder and replay ledger for E2EE sealed push notifications.
//!
//! Mirror of `src-tauri/src/remote/push_seal.rs`: AES-256-GCM with dedicated HKDF-SHA256 key
//! derivation (`info = b"ferryx-push-seal-v1"`, implemented via `hmac` + `sha2` matching
//! `src/biometric/mod.rs`), canonical AAD `format!("{grant}\0{id}\0{kind}")`, `MAX_SEALED_BYTES`,
//! and [`SeqLedger`] replay protection with explicit [`SeqLedger::reset_grant`].

use aes_gcm::aead::{Aead, KeyInit, Payload};
use aes_gcm::{Aes256Gcm, Nonce};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use hmac::{Hmac, Mac};
use rand::rngs::OsRng;
use rand::RngCore;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::Path;
use zeroize::{Zeroize, Zeroizing};

/// Envelope schema version.
pub const SEAL_VERSION: u8 = 1;
/// Hard cap on plaintext payload bytes before encryption.
pub const MAX_SEALED_BYTES: usize = 2048;
/// AES-256-GCM key length in bytes.
pub const KEY_LEN: usize = 32;
/// AES-256-GCM 96-bit nonce length in bytes.
pub const NONCE_LEN: usize = 12;
/// Dedicated HKDF-SHA256 `info` label separating push sealing from all other key domains.
pub const PUSH_SEAL_INFO: &[u8] = b"ferryx-push-seal-v1";
/// Maximum recent message IDs retained per grant for duplicate replay detection.
pub const MAX_RECENT_IDS: usize = 128;
/// Shared iOS App Group Keychain service for E2EE push seal keys.
#[cfg_attr(not(any(target_os = "ios", test)), allow(dead_code))]
pub const KEYCHAIN_SERVICE: &str = "com.ferryx.mobile.push-seal";
/// Legacy single-key Keychain account fallback.
#[cfg_attr(not(any(target_os = "ios", test)), allow(dead_code))]
pub const KEYCHAIN_MASTER_KEY_ACCOUNT: &str = "master-key-v1";
/// Per-grant Keychain account prefix (`"seal-key:<grant>"`).
#[cfg_attr(not(any(target_os = "ios", test)), allow(dead_code))]
pub const KEYCHAIN_SEAL_KEY_PREFIX: &str = "seal-key:";

/// Returns the Keychain account name for `grant` (`"seal-key:<grant>"`, or
/// [`KEYCHAIN_MASTER_KEY_ACCOUNT`] when blank).
#[cfg_attr(not(any(target_os = "ios", test)), allow(dead_code))]
pub fn seal_key_account(grant: &str) -> String {
    let trimmed = grant.trim();
    if trimmed.is_empty() {
        KEYCHAIN_MASTER_KEY_ACCOUNT.to_string()
    } else {
        format!("{KEYCHAIN_SEAL_KEY_PREFIX}{trimmed}")
    }
}

/// Validates a device grant identifier before using it as a Keychain/preference key.
pub fn validate_grant(grant: &str) -> Result<String, String> {
    let trimmed = grant.trim();
    if trimmed.is_empty() || trimmed.len() > 200 || !trimmed.bytes().all(|b| b.is_ascii_graphic()) {
        return Err("invalid push grant identifier".to_string());
    }
    Ok(trimmed.to_string())
}

/// Generates a fresh CSPRNG 32-byte push seal key encoded as base64url (no padding).
#[cfg_attr(
    not(any(target_os = "ios", target_os = "android", test)),
    allow(dead_code)
)]
pub fn generate_seal_key_b64() -> String {
    let mut raw = Zeroizing::new([0u8; KEY_LEN]);
    OsRng.fill_bytes(raw.as_mut());
    URL_SAFE_NO_PAD.encode(raw.as_ref())
}

/// Storage abstraction for persisting per-grant 32-byte push seal keys across platforms/tests.
#[cfg_attr(not(any(target_os = "ios", test)), allow(dead_code))]
pub trait SealKeyStore {
    fn load(&self, grant: &str) -> Result<Option<String>, String>;
    fn store(&self, grant: &str, seal_key_b64: &str) -> Result<(), String>;
}

/// Returns an existing valid 32-byte base64url seal key for `grant`, or generates and persists a
/// new one.
#[cfg_attr(not(any(target_os = "ios", test)), allow(dead_code))]
pub fn ensure_push_seal_key_with_store(
    store: &dyn SealKeyStore,
    grant: &str,
) -> Result<String, String> {
    let grant = validate_grant(grant)?;
    if let Some(existing) = store.load(&grant)? {
        if let Ok(decoded) = decode_key_b64(&existing) {
            return Ok(URL_SAFE_NO_PAD.encode(decoded.as_ref()));
        }
    }
    let generated = generate_seal_key_b64();
    store.store(&grant, &generated)?;
    Ok(generated)
}

// security-framework-sys does not declare these two.
#[cfg(target_os = "ios")]
#[link(name = "Security", kind = "framework")]
extern "C" {
    static kSecAttrAccessible: core_foundation::string::CFStringRef;
    static kSecAttrAccessibleAfterFirstUnlockThisDeviceOnly: core_foundation::string::CFStringRef;
}

#[cfg(target_os = "ios")]
struct IosKeychainSealStore;

#[cfg(target_os = "ios")]
impl IosKeychainSealStore {
    fn cf_key(constant: core_foundation::string::CFStringRef) -> core_foundation::string::CFString {
        use core_foundation::base::TCFType;
        // SAFETY: Security.framework key constants are immortal CFStrings.
        unsafe { core_foundation::string::CFString::wrap_under_get_rule(constant) }
    }

    fn base_query(
        account: &str,
    ) -> Vec<(
        core_foundation::string::CFString,
        core_foundation::base::CFType,
    )> {
        use core_foundation::base::TCFType;
        use core_foundation::string::CFString;
        use security_framework_sys::item::{
            kSecAttrAccount, kSecAttrService, kSecClass, kSecClassGenericPassword,
        };
        vec![
            (
                Self::cf_key(unsafe { kSecClass }),
                Self::cf_key(unsafe { kSecClassGenericPassword }).as_CFType(),
            ),
            (
                Self::cf_key(unsafe { kSecAttrService }),
                CFString::new(KEYCHAIN_SERVICE).as_CFType(),
            ),
            (
                Self::cf_key(unsafe { kSecAttrAccount }),
                CFString::new(account).as_CFType(),
            ),
        ]
    }
}

#[cfg(target_os = "ios")]
impl SealKeyStore for IosKeychainSealStore {
    fn load(&self, grant: &str) -> Result<Option<String>, String> {
        use core_foundation::base::{CFTypeRef, TCFType};
        use core_foundation::boolean::CFBoolean;
        use core_foundation::data::{CFData, CFDataRef};
        use core_foundation::dictionary::CFDictionary;
        use security_framework_sys::base::{errSecItemNotFound, errSecSuccess};
        use security_framework_sys::item::kSecReturnData;
        use security_framework_sys::keychain_item::SecItemCopyMatching;

        let account = seal_key_account(grant);
        let mut pairs = Self::base_query(&account);
        pairs.push((
            Self::cf_key(unsafe { kSecReturnData }),
            CFBoolean::true_value().as_CFType(),
        ));
        let query = CFDictionary::from_CFType_pairs(&pairs);
        let mut result: CFTypeRef = std::ptr::null();
        // SAFETY: valid CFDictionary query and out-pointer.
        let status = unsafe { SecItemCopyMatching(query.as_concrete_TypeRef(), &mut result) };
        if status == errSecItemNotFound {
            return Ok(None);
        }
        if status != errSecSuccess || result.is_null() {
            return Err(format!("iOS keychain read failed (status {status})"));
        }
        // SAFETY: with kSecReturnData, result is an owned CFDataRef.
        let data = unsafe { CFData::wrap_under_create_rule(result as CFDataRef) };
        let bytes = data.bytes();
        if bytes.len() != KEY_LEN {
            return Ok(None);
        }
        Ok(Some(URL_SAFE_NO_PAD.encode(bytes)))
    }

    fn store(&self, grant: &str, seal_key_b64: &str) -> Result<(), String> {
        use core_foundation::base::TCFType;
        use core_foundation::data::CFData;
        use core_foundation::dictionary::CFDictionary;
        use security_framework_sys::base::{errSecDuplicateItem, errSecSuccess};
        use security_framework_sys::item::kSecValueData;
        use security_framework_sys::keychain_item::{SecItemAdd, SecItemDelete};

        let raw = decode_key_b64(seal_key_b64).map_err(|e| e.to_string())?;
        let account = seal_key_account(grant);
        let existing = CFDictionary::from_CFType_pairs(&Self::base_query(&account));
        // SAFETY: removes any stale/corrupt item before adding the fresh key.
        let _ = unsafe { SecItemDelete(existing.as_concrete_TypeRef()) };

        let mut attrs = Self::base_query(&account);
        attrs.push((
            Self::cf_key(unsafe { kSecValueData }),
            CFData::from_buffer(raw.as_ref()).as_CFType(),
        ));
        attrs.push((
            Self::cf_key(unsafe { kSecAttrAccessible }),
            Self::cf_key(unsafe { kSecAttrAccessibleAfterFirstUnlockThisDeviceOnly }).as_CFType(),
        ));
        let attrs = CFDictionary::from_CFType_pairs(&attrs);
        // SAFETY: valid CFDictionary attributes; no output ref requested.
        let status = unsafe { SecItemAdd(attrs.as_concrete_TypeRef(), std::ptr::null_mut()) };
        if status == errSecSuccess || status == errSecDuplicateItem {
            Ok(())
        } else {
            Err(format!("iOS keychain write failed (status {status})"))
        }
    }
}

/// Ensures a 32-byte push seal key exists for `grant` in shared iOS App Group Keychain or
/// Android private storage, returning its base64url encoding.
#[cfg(target_os = "ios")]
pub fn ensure_push_seal_key(grant: &str) -> Result<String, String> {
    ensure_push_seal_key_with_store(&IosKeychainSealStore, grant)
}

/// Ensures a 32-byte push seal key exists for `grant` in Android private `SharedPreferences` via
/// `com.ferryx.mobile.NotificationTapBridge.ensurePushSealKey`, returning its base64url encoding.
#[cfg(target_os = "android")]
pub fn ensure_push_seal_key(grant: &str) -> Result<String, String> {
    use jni::objects::{JClass, JObject, JString, JValue};
    use jni::{JNIEnv, JavaVM};

    const BRIDGE_CLASS: &str = "com.ferryx.mobile.NotificationTapBridge";
    let grant = validate_grant(grant)?;
    let candidate = generate_seal_key_b64();

    let context = ndk_context::android_context();
    // SAFETY: ndk-context exposes the live JavaVM and Android application context.
    let vm = unsafe { JavaVM::from_raw(context.vm().cast()) }
        .map_err(|e| format!("Android JVM unavailable: {e}"))?;
    let app_context = unsafe { JObject::from_raw(context.context().cast()) };
    let mut guard = vm
        .attach_current_thread()
        .map_err(|e| format!("Android JNI attach failed: {e}"))?;
    let env: &mut JNIEnv = &mut guard;
    let outcome = (|| -> jni::errors::Result<String> {
        let loader = env
            .call_method(
                &app_context,
                "getClassLoader",
                "()Ljava/lang/ClassLoader;",
                &[],
            )?
            .l()?;
        let class_name = env.new_string(BRIDGE_CLASS)?;
        let class = env
            .call_method(
                &loader,
                "loadClass",
                "(Ljava/lang/String;)Ljava/lang/Class;",
                &[JValue::Object(&class_name)],
            )?
            .l()?;
        let j_grant = env.new_string(&grant)?;
        let j_candidate = env.new_string(&candidate)?;
        let returned = env
            .call_static_method(
                &JClass::from(class),
                "ensurePushSealKey",
                "(Landroid/content/Context;Ljava/lang/String;Ljava/lang/String;)Ljava/lang/String;",
                &[
                    JValue::Object(&app_context),
                    JValue::Object(&j_grant),
                    JValue::Object(&j_candidate),
                ],
            )?
            .l()?;
        Ok(String::from(env.get_string(&JString::from(returned))?))
    })();
    match outcome {
        Ok(encoded) => {
            let decoded = decode_key_b64(&encoded).map_err(|e| e.to_string())?;
            Ok(URL_SAFE_NO_PAD.encode(decoded.as_ref()))
        }
        Err(err) => {
            let _ = env.exception_clear();
            Err(format!("Android seal key storage failed: {err}"))
        }
    }
}

/// Non-mobile host fallback (`cargo test` / desktop check).
#[cfg(not(any(target_os = "ios", target_os = "android")))]
pub fn ensure_push_seal_key(grant: &str) -> Result<String, String> {
    let _ = validate_grant(grant)?;
    Err("push seal key storage is only available on iOS and Android".to_string())
}

/// Typed errors produced by push sealing, unsealing, and replay ledger operations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PushSealError {
    PayloadTooLarge { size: usize },
    UnsupportedVersion(u8),
    InvalidKey,
    InvalidNonce,
    InvalidEncoding(String),
    AuthFailed,
    ReplayRejected { grant: String, seq: u64, id: String },
    CryptoFailed,
    Storage(String),
}

impl std::fmt::Display for PushSealError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::PayloadTooLarge { size } => {
                write!(
                    f,
                    "push payload exceeds MAX_SEALED_BYTES ({size} > {MAX_SEALED_BYTES})"
                )
            }
            Self::UnsupportedVersion(v) => write!(f, "unsupported sealed push version: {v}"),
            Self::InvalidKey => write!(f, "invalid push seal key length or encoding"),
            Self::InvalidNonce => write!(f, "invalid nonce length or encoding"),
            Self::InvalidEncoding(e) => write!(f, "invalid base64url encoding: {e}"),
            Self::AuthFailed => write!(f, "AEAD authentication failed"),
            Self::ReplayRejected { grant, seq, id } => {
                write!(
                    f,
                    "replayed or out-of-order push envelope (grant={grant}, seq={seq}, id={id})"
                )
            }
            Self::CryptoFailed => write!(f, "push seal encryption failed"),
            Self::Storage(e) => write!(f, "seq ledger storage error: {e}"),
        }
    }
}

impl std::error::Error for PushSealError {}

/// Wire envelope carried inside a sealed push notification.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SealedEnvelope {
    pub v: u8,
    pub grant: String,
    pub id: String,
    pub kind: String,
    pub seq: u64,
    pub structural_key: String,
    pub nonce: String,
    pub ct: String,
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

/// RFC 5869 HKDF-SHA256 extract-then-expand (single 32-byte block `T(1)`) using `hmac` + `sha2`.
pub fn derive_push_key(master_key: &[u8], salt: &[u8], info: &[u8]) -> Zeroizing<[u8; KEY_LEN]> {
    let zero_salt = [0u8; 32];
    let effective_salt = if salt.is_empty() {
        zero_salt.as_slice()
    } else {
        salt
    };
    let prk = hmac_sha256(effective_salt, master_key);
    let mut expand_input = Vec::with_capacity(info.len() + 1);
    expand_input.extend_from_slice(info);
    expand_input.push(0x01);
    let okm = hmac_sha256(prk.as_ref(), &expand_input);
    expand_input.zeroize();
    okm
}

/// Convenience helper deriving the push sealing key under the dedicated [`PUSH_SEAL_INFO`] domain.
pub fn derive_default_push_key(master_key: &[u8; KEY_LEN]) -> Zeroizing<[u8; KEY_LEN]> {
    derive_push_key(master_key, &[], PUSH_SEAL_INFO)
}

/// Canonical AAD binding the envelope's routing metadata to its ciphertext:
/// `format!("{grant}\0{id}\0{kind}")`.
pub fn canonical_aad(grant: &str, id: &str, kind: &str) -> Vec<u8> {
    format!("{grant}\0{id}\0{kind}").into_bytes()
}

/// Deterministic notification coalescing key for `(kind, session_id, action_type)`.
pub fn structural_key(kind: &str, session_id: &str, action_type: &str) -> String {
    let clean = |s: &str| {
        s.chars()
            .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
            .collect::<String>()
    };
    format!(
        "{}:{}:{}",
        clean(kind),
        clean(session_id),
        clean(action_type)
    )
}

/// Decodes a 32-byte base64url (no-pad) or standard base64 key.
pub fn decode_key_b64(encoded: &str) -> Result<Zeroizing<[u8; KEY_LEN]>, PushSealError> {
    let trimmed = encoded.trim();
    let decoded = URL_SAFE_NO_PAD
        .decode(trimmed)
        .or_else(|_| base64::engine::general_purpose::STANDARD.decode(trimmed))
        .map_err(|_| PushSealError::InvalidKey)?;
    if decoded.len() != KEY_LEN {
        return Err(PushSealError::InvalidKey);
    }
    let mut key = Zeroizing::new([0u8; KEY_LEN]);
    key.copy_from_slice(&decoded);
    Ok(key)
}

/// Seals `plaintext_json` with AES-256-GCM using a fresh CSPRNG 96-bit nonce (`OsRng`).
#[allow(dead_code)]
pub fn seal_push_envelope(
    master_key: &[u8; KEY_LEN],
    grant: &str,
    id: &str,
    kind: &str,
    seq: u64,
    structural_key: &str,
    plaintext_json: &[u8],
) -> Result<SealedEnvelope, PushSealError> {
    let mut nonce = [0u8; NONCE_LEN];
    OsRng.fill_bytes(&mut nonce);
    seal_push_envelope_with_nonce(
        master_key,
        grant,
        id,
        kind,
        seq,
        structural_key,
        &nonce,
        plaintext_json,
    )
}

/// Deterministic sealing helper accepting an explicit 96-bit nonce.
#[allow(clippy::too_many_arguments)]
pub fn seal_push_envelope_with_nonce(
    master_key: &[u8; KEY_LEN],
    grant: &str,
    id: &str,
    kind: &str,
    seq: u64,
    structural_key: &str,
    nonce: &[u8; NONCE_LEN],
    plaintext_json: &[u8],
) -> Result<SealedEnvelope, PushSealError> {
    if plaintext_json.len() > MAX_SEALED_BYTES {
        return Err(PushSealError::PayloadTooLarge {
            size: plaintext_json.len(),
        });
    }
    let key = derive_default_push_key(master_key);
    let cipher = Aes256Gcm::new_from_slice(key.as_ref()).map_err(|_| PushSealError::InvalidKey)?;
    let aad = canonical_aad(grant, id, kind);
    let ciphertext = cipher
        .encrypt(
            Nonce::from_slice(nonce),
            Payload {
                msg: plaintext_json,
                aad: &aad,
            },
        )
        .map_err(|_| PushSealError::CryptoFailed)?;
    Ok(SealedEnvelope {
        v: SEAL_VERSION,
        grant: grant.to_string(),
        id: id.to_string(),
        kind: kind.to_string(),
        seq,
        structural_key: structural_key.to_string(),
        nonce: URL_SAFE_NO_PAD.encode(nonce),
        ct: URL_SAFE_NO_PAD.encode(ciphertext),
    })
}

/// Verifies envelope version, AAD, and AES-256-GCM tag, returning the decrypted payload bytes.
pub fn unseal_push_envelope(
    master_key: &[u8; KEY_LEN],
    envelope: &SealedEnvelope,
) -> Result<Vec<u8>, PushSealError> {
    if envelope.v != SEAL_VERSION {
        return Err(PushSealError::UnsupportedVersion(envelope.v));
    }
    let nonce_bytes = URL_SAFE_NO_PAD
        .decode(envelope.nonce.trim())
        .map_err(|e| PushSealError::InvalidEncoding(e.to_string()))?;
    if nonce_bytes.len() != NONCE_LEN {
        return Err(PushSealError::InvalidNonce);
    }
    let ct_bytes = URL_SAFE_NO_PAD
        .decode(envelope.ct.trim())
        .map_err(|e| PushSealError::InvalidEncoding(e.to_string()))?;
    let key = derive_default_push_key(master_key);
    let cipher = Aes256Gcm::new_from_slice(key.as_ref()).map_err(|_| PushSealError::InvalidKey)?;
    let aad = canonical_aad(&envelope.grant, &envelope.id, &envelope.kind);
    let plaintext = cipher
        .decrypt(
            Nonce::from_slice(&nonce_bytes),
            Payload {
                msg: &ct_bytes,
                aad: &aad,
            },
        )
        .map_err(|_| PushSealError::AuthFailed)?;
    if plaintext.len() > MAX_SEALED_BYTES {
        return Err(PushSealError::PayloadTooLarge {
            size: plaintext.len(),
        });
    }
    Ok(plaintext)
}

/// Authenticates and decrypts `envelope`, rejecting replays and advancing `ledger` only after
/// AEAD authentication succeeds.
pub fn unseal_with_ledger(
    master_key: &[u8; KEY_LEN],
    envelope: &SealedEnvelope,
    ledger: &mut SeqLedger,
) -> Result<Vec<u8>, PushSealError> {
    ledger.check(&envelope.grant, envelope.seq, &envelope.id)?;
    let plaintext = unseal_push_envelope(master_key, envelope)?;
    ledger.record(&envelope.grant, envelope.seq, &envelope.id);
    Ok(plaintext)
}

/// SHA-256 hex digest of a canonical AAD.
#[allow(dead_code)]
pub fn aad_sha256_hex(grant: &str, id: &str, kind: &str) -> String {
    format!("{:x}", Sha256::digest(canonical_aad(grant, id, kind)))
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct GrantLedgerState {
    floor: u64,
    recent_ids: VecDeque<String>,
    #[serde(skip)]
    recent_set: BTreeSet<String>,
}

impl GrantLedgerState {
    fn rebuild_set(&mut self) {
        self.recent_set = self.recent_ids.iter().cloned().collect();
    }
}

/// Persisted per-grant monotonic sequence floor and bounded recent-ID set for replay protection.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SeqLedger {
    grants: BTreeMap<String, GrantLedgerState>,
}

impl SeqLedger {
    pub fn new() -> Self {
        Self::default()
    }

    /// Rejects `seq == 0`, `seq <= floor`, or any `id` already seen in the recent-ID window.
    pub fn check(&self, grant: &str, seq: u64, id: &str) -> Result<(), PushSealError> {
        if let Some(state) = self.grants.get(grant) {
            if seq == 0 || seq <= state.floor || state.recent_set.contains(id) {
                return Err(PushSealError::ReplayRejected {
                    grant: grant.to_string(),
                    seq,
                    id: id.to_string(),
                });
            }
        } else if seq == 0 {
            return Err(PushSealError::ReplayRejected {
                grant: grant.to_string(),
                seq,
                id: id.to_string(),
            });
        }
        Ok(())
    }

    /// Advances the grant's floor to `seq` and records `id` in the bounded recent-ID window.
    pub fn record(&mut self, grant: &str, seq: u64, id: &str) {
        let state = self.grants.entry(grant.to_string()).or_default();
        if seq > state.floor {
            state.floor = seq;
        }
        if state.recent_set.insert(id.to_string()) {
            state.recent_ids.push_back(id.to_string());
            while state.recent_ids.len() > MAX_RECENT_IDS {
                if let Some(old) = state.recent_ids.pop_front() {
                    state.recent_set.remove(&old);
                }
            }
        }
    }

    /// Returns the current monotonic sequence floor for `grant` (`0` if unseen/reset).
    pub fn floor(&self, grant: &str) -> u64 {
        self.grants.get(grant).map_or(0, |s| s.floor)
    }

    /// Clears the monotonic floor and recent-ID set for `grant` (called on device re-pair or
    /// seal-key rotation so fresh `seq = 1` envelopes are accepted).
    pub fn reset_grant(&mut self, grant: &str) {
        self.grants.remove(grant);
    }

    /// Loads a persisted ledger from `path`. Missing files return an empty ledger.
    pub fn load_from_path(path: &Path) -> Result<Self, PushSealError> {
        let bytes = match std::fs::read(path) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Self::new()),
            Err(e) => return Err(PushSealError::Storage(e.to_string())),
        };
        let mut ledger: Self =
            serde_json::from_slice(&bytes).map_err(|e| PushSealError::Storage(e.to_string()))?;
        for state in ledger.grants.values_mut() {
            state.rebuild_set();
        }
        Ok(ledger)
    }

    /// Atomically persists the ledger to `path` (temp file + rename).
    pub fn save_to_path(&self, path: &Path) -> Result<(), PushSealError> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| PushSealError::Storage(e.to_string()))?;
        }
        let bytes = serde_json::to_vec(self).map_err(|e| PushSealError::Storage(e.to_string()))?;
        let tmp = path.with_extension("tmp");
        std::fs::write(&tmp, &bytes).map_err(|e| PushSealError::Storage(e.to_string()))?;
        if let Err(e) = std::fs::rename(&tmp, path) {
            let _ = std::fs::remove_file(&tmp);
            return Err(PushSealError::Storage(e.to_string()));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_key() -> [u8; KEY_LEN] {
        core::array::from_fn(|i| i as u8)
    }

    #[test]
    fn seal_and_unseal_round_trip_advances_ledger() {
        let key = test_key();
        let skey = structural_key("decision", "sess-42", "tool_approval");
        let plaintext = br#"{"agent_id":"sess-42","state":"decision","title":"Approve?"}"#;
        let envelope =
            seal_push_envelope(&key, "grant-1", "msg-42", "decision", 42, &skey, plaintext)
                .expect("seal succeeds");
        assert_eq!(envelope.v, 1);
        assert_eq!(envelope.seq, 42);
        assert_eq!(envelope.structural_key, "decision:sess-42:tool_approval");

        let mut ledger = SeqLedger::new();
        let out = unseal_with_ledger(&key, &envelope, &mut ledger).expect("unseal succeeds");
        assert_eq!(out, plaintext);
        assert_eq!(ledger.floor("grant-1"), 42);
    }

    #[test]
    fn aad_tamper_and_wrong_key_fail_auth() {
        let key = test_key();
        let plaintext = br#"{"state":"decision"}"#;
        let envelope = seal_push_envelope(
            &key,
            "grant-1",
            "msg-1",
            "decision",
            1,
            "decision:s:a",
            plaintext,
        )
        .expect("seal succeeds");

        let mut tampered_kind = envelope.clone();
        tampered_kind.kind = "finished".to_string();
        assert_eq!(
            unseal_push_envelope(&key, &tampered_kind),
            Err(PushSealError::AuthFailed)
        );

        let mut wrong_key = key;
        wrong_key[0] ^= 0xff;
        assert_eq!(
            unseal_push_envelope(&wrong_key, &envelope),
            Err(PushSealError::AuthFailed)
        );
    }

    #[test]
    fn payload_over_max_sealed_bytes_is_rejected() {
        let key = test_key();
        let oversized = vec![b'a'; MAX_SEALED_BYTES + 1];
        assert_eq!(
            seal_push_envelope(
                &key,
                "grant-1",
                "msg-big",
                "decision",
                1,
                "decision:s:a",
                &oversized
            ),
            Err(PushSealError::PayloadTooLarge {
                size: MAX_SEALED_BYTES + 1
            })
        );
    }

    #[test]
    fn ledger_rejects_replays_and_reset_grant_allows_seq_one() {
        let key = test_key();
        let mut ledger = SeqLedger::new();
        let env42 = seal_push_envelope(
            &key,
            "grant-1",
            "msg-42",
            "decision",
            42,
            "decision:s:a",
            br#"{"seq":42}"#,
        )
        .unwrap();
        unseal_with_ledger(&key, &env42, &mut ledger).unwrap();

        assert!(matches!(
            unseal_with_ledger(&key, &env42, &mut ledger),
            Err(PushSealError::ReplayRejected { seq: 42, .. })
        ));

        let env41 = seal_push_envelope(
            &key,
            "grant-1",
            "msg-41",
            "decision",
            41,
            "decision:s:a",
            br#"{"seq":41}"#,
        )
        .unwrap();
        assert!(matches!(
            unseal_with_ledger(&key, &env41, &mut ledger),
            Err(PushSealError::ReplayRejected { seq: 41, .. })
        ));

        ledger.reset_grant("grant-1");
        assert_eq!(ledger.floor("grant-1"), 0);
        let env1 = seal_push_envelope(
            &key,
            "grant-1",
            "msg-1",
            "decision",
            1,
            "decision:s:a",
            br#"{"seq":1}"#,
        )
        .unwrap();
        assert_eq!(
            unseal_with_ledger(&key, &env1, &mut ledger).unwrap(),
            br#"{"seq":1}"#
        );
        assert_eq!(ledger.floor("grant-1"), 1);
    }

    #[test]
    fn ledger_persists_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("seq-ledger.json");
        let mut ledger = SeqLedger::new();
        ledger.record("grant-a", 7, "id-7");
        ledger.save_to_path(&path).unwrap();

        let loaded = SeqLedger::load_from_path(&path).unwrap();
        assert_eq!(loaded.floor("grant-a"), 7);
        assert!(loaded.check("grant-a", 7, "id-7").is_err());
        assert!(loaded.check("grant-a", 8, "id-8").is_ok());
    }

    #[test]
    fn deterministic_vector_matches_desktop_domain() {
        let master_key = test_key();
        let nonce: [u8; NONCE_LEN] = core::array::from_fn(|i| i as u8);
        let plaintext = br#"{"agent_id":"sess-abc","state":"decision","title":"Decision needed","body":"Agent needs approval"}"#;
        let skey = structural_key("decision", "sess-abc", "tool_approval");
        let env = seal_push_envelope_with_nonce(
            &master_key,
            "dev-grant-01",
            "notif-0001",
            "decision",
            42,
            &skey,
            &nonce,
            plaintext,
        )
        .unwrap();
        let out = unseal_push_envelope(&master_key, &env).unwrap();
        assert_eq!(out, plaintext);

        let other = derive_push_key(master_key.as_ref(), &[], b"ferryx-secret-seal-v1");
        assert_ne!(
            derive_default_push_key(&master_key).as_ref(),
            other.as_ref()
        );
    }

    #[test]
    fn decode_key_b64_accepts_base64url_and_standard() {
        let key = test_key();
        let url_b64 = URL_SAFE_NO_PAD.encode(key);
        assert_eq!(decode_key_b64(&url_b64).unwrap().as_ref(), &key);
        let std_b64 = base64::engine::general_purpose::STANDARD.encode(key);
        assert_eq!(decode_key_b64(&std_b64).unwrap().as_ref(), &key);
        assert_eq!(decode_key_b64("short"), Err(PushSealError::InvalidKey));
    }

    #[test]
    fn seal_key_account_and_store_persist_and_reuse_32_byte_keys() {
        use std::cell::RefCell;

        assert_eq!(seal_key_account("dev-grant-01"), "seal-key:dev-grant-01");
        assert_eq!(seal_key_account("   "), "master-key-v1");
        assert!(validate_grant("").is_err());
        assert!(validate_grant("bad grant").is_err());
        assert!(validate_grant("dev-grant-01").is_ok());

        struct MemStore(RefCell<BTreeMap<String, String>>);
        impl SealKeyStore for MemStore {
            fn load(&self, grant: &str) -> Result<Option<String>, String> {
                Ok(self.0.borrow().get(grant).cloned())
            }
            fn store(&self, grant: &str, seal_key_b64: &str) -> Result<(), String> {
                self.0
                    .borrow_mut()
                    .insert(grant.to_string(), seal_key_b64.to_string());
                Ok(())
            }
        }

        let store = MemStore(RefCell::new(BTreeMap::new()));
        let first = ensure_push_seal_key_with_store(&store, "dev-grant-01").unwrap();
        let decoded = decode_key_b64(&first).unwrap();
        assert_eq!(decoded.len(), KEY_LEN);
        assert_eq!(
            ensure_push_seal_key_with_store(&store, "dev-grant-01").unwrap(),
            first,
            "reuses existing key for same grant"
        );

        let second = ensure_push_seal_key_with_store(&store, "dev-grant-02").unwrap();
        assert_ne!(second, first, "distinct grants receive distinct keys");

        // Corrupt entry is replaced cleanly.
        store.store("dev-grant-03", "not-a-valid-key").unwrap();
        let repaired = ensure_push_seal_key_with_store(&store, "dev-grant-03").unwrap();
        assert_eq!(decode_key_b64(&repaired).unwrap().len(), KEY_LEN);

        // Generated key seals/unseals envelopes end-to-end.
        let envelope = seal_push_envelope(
            &decoded,
            "dev-grant-01",
            "id-1",
            "decision",
            1,
            "decision:sess:tool",
            br#"{"url":"/?panel=decision&session=mac%3As1"}"#,
        )
        .unwrap();
        assert_eq!(
            unseal_push_envelope(&decoded, &envelope).unwrap(),
            br#"{"url":"/?panel=decision&session=mac%3As1"}"#
        );
    }

    #[test]
    fn contracts_wire_vectors_round_trip_in_mobile_push_seal() {
        let raw = include_str!("../../../contracts/notification-wire-vectors.json");
        let root: serde_json::Value = serde_json::from_str(raw).unwrap();
        let sealed = &root["sealedPush"];
        let master = decode_key_b64(sealed["masterKeyB64url"].as_str().unwrap()).unwrap();
        assert_eq!(
            URL_SAFE_NO_PAD.encode(derive_default_push_key(&master).as_ref()),
            sealed["derivedKeyB64url"].as_str().unwrap()
        );

        let mut ledger = SeqLedger::new();
        let alert_env: SealedEnvelope =
            serde_json::from_value(sealed["alert"]["apns"]["envelope"].clone()).unwrap();
        let alert_pt = unseal_with_ledger(&master, &alert_env, &mut ledger).unwrap();
        assert_eq!(
            std::str::from_utf8(&alert_pt).unwrap(),
            sealed["alert"]["plaintext"].as_str().unwrap()
        );

        let clear_env: SealedEnvelope =
            serde_json::from_value(sealed["clear"]["apns"]["envelope"].clone()).unwrap();
        let clear_pt = unseal_with_ledger(&master, &clear_env, &mut ledger).unwrap();
        assert_eq!(
            std::str::from_utf8(&clear_pt).unwrap(),
            sealed["clear"]["plaintext"].as_str().unwrap()
        );
    }
}
