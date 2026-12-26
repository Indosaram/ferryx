//! End-to-end encrypted (E2EE) sealed push notifications using AES-256-GCM + AAD + `SeqLedger`.
//!
//! Each push envelope encrypts the JSON payload under a dedicated HKDF-SHA256 derived key
//! (`info = b"ferryx-push-seal-v1"`, strictly separated from biometric and attach-transport key
//! domains, implemented via existing `hmac` + `sha2` crates). The outer APNs/FCM alert remains
//! strictly generic/scrubbed so push relays never observe plaintext notification content.
//!
//! Byte-identical mirror of `mobile/src-tauri/src/push_seal.rs` and pinned by the shared
//! deterministic cross-language JSON test vector ([`PUSH_SEAL_TEST_VECTOR_JSON`]).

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
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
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
/// Dedicated HKDF-SHA256 `info` label for deriving the opaque structural key HMAC key.
pub const PUSH_SKEY_INFO: &[u8] = b"ferryx-push-skey-v1";
/// Maximum recent message IDs retained per grant for duplicate replay detection.
pub const MAX_RECENT_IDS: usize = 128;

static LEDGER_TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Deterministic cross-language test vector (reused by mobile Rust, Swift, and Kotlin tests).
///
/// Fields:
/// - `master_key_b64url`: 32-byte input key material (base64url no-pad)
/// - `derived_key_b64url`: 32-byte HKDF-SHA256 derived AES-256-GCM key (base64url no-pad)
/// - `grant`, `id`, `kind`, `seq`, `structural_key`, `nonce_b64url`, `ct_b64url`
/// - `plaintext`: exact UTF-8 JSON string expected on decryption
pub const PUSH_SEAL_TEST_VECTOR_JSON: &str = r#"{
  "v": 1,
  "master_key_b64url": "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8",
  "derived_key_b64url": "tBY7fMdiwMfUND8ke2DvroDfhcWNL0-v8OFqs2V_zRk",
  "grant": "dev-grant-01",
  "id": "notif-0001",
  "kind": "decision",
  "seq": 42,
  "structural_key": "decision:sess-abc:tool_approval",
  "nonce_b64url": "AAECAwQFBgcICQoL",
  "ct_b64url": "MbjVKG3m4CJDMnfFb3zV0npqopaCprvgRNyWAsDsb-LqsizrMexpNC299PUeaKxSam8dHx2iEQm69ixKsg4CS4ql0H_QkaDzBGiTHS7pM4h_M9GorKC2YDtsYtkLk1mD8YOTTenjBbxTaKGMeie-d6nb",
  "plaintext": "{\"agent_id\":\"sess-abc\",\"state\":\"decision\",\"title\":\"Decision needed\",\"body\":\"Agent needs approval\"}"
}"#;

/// Typed errors produced by push sealing, unsealing, and replay ledger operations.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PushSealError {
    #[error("push payload exceeds MAX_SEALED_BYTES ({size} > {MAX_SEALED_BYTES})")]
    PayloadTooLarge { size: usize },
    #[error("unsupported sealed push version: {0}")]
    UnsupportedVersion(u8),
    #[error("invalid push seal key length or encoding")]
    InvalidKey,
    #[error("invalid nonce length or encoding")]
    InvalidNonce,
    #[error("invalid base64url encoding: {0}")]
    InvalidEncoding(String),
    #[error("AEAD authentication failed")]
    AuthFailed,
    #[error("replayed or out-of-order push envelope (grant={grant}, seq={seq}, id={id})")]
    ReplayRejected { grant: String, seq: u64, id: String },
    #[error("push seal encryption failed")]
    CryptoFailed,
    #[error("seq ledger storage error: {0}")]
    Storage(String),
}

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
///
/// Matches the HKDF expansion pattern in `mobile/src-tauri/src/biometric/mod.rs` without adding
/// an external `hkdf` crate.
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

/// Canonical AAD binding the envelope's version and routing/replay/coalescing metadata to its
/// ciphertext:
/// `[version: u8] || len_be32(grant) || grant_utf8 || len_be32(id) || id_utf8 || len_be32(kind) || kind_utf8 || seq_be64 || len_be32(structural_key) || structural_key_utf8`.
pub fn canonical_aad(
    version: u8,
    grant: &str,
    id: &str,
    kind: &str,
    seq: u64,
    structural_key: &str,
) -> Vec<u8> {
    let grant_bytes = grant.as_bytes();
    let id_bytes = id.as_bytes();
    let kind_bytes = kind.as_bytes();
    let skey_bytes = structural_key.as_bytes();
    let mut aad = Vec::with_capacity(
        1 + 4
            + grant_bytes.len()
            + 4
            + id_bytes.len()
            + 4
            + kind_bytes.len()
            + 8
            + 4
            + skey_bytes.len(),
    );
    aad.push(version);
    aad.extend_from_slice(&(grant_bytes.len() as u32).to_be_bytes());
    aad.extend_from_slice(grant_bytes);
    aad.extend_from_slice(&(id_bytes.len() as u32).to_be_bytes());
    aad.extend_from_slice(id_bytes);
    aad.extend_from_slice(&(kind_bytes.len() as u32).to_be_bytes());
    aad.extend_from_slice(kind_bytes);
    aad.extend_from_slice(&seq.to_be_bytes());
    aad.extend_from_slice(&(skey_bytes.len() as u32).to_be_bytes());
    aad.extend_from_slice(skey_bytes);
    aad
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

/// Derives an opaque, deterministic coalescing token (`"sk:<32 lowercase hex chars>"`) for
/// `raw_structural_key` under a dedicated HKDF-SHA256 subkey (`PUSH_SKEY_INFO`), preventing
/// push relays from observing session, host, or action identifiers in `thread-id`/`structural_key`.
pub fn opaque_structural_key(master_key: &[u8; KEY_LEN], raw_structural_key: &str) -> String {
    use std::fmt::Write as _;
    let derived = derive_push_key(master_key, &[], PUSH_SKEY_INFO);
    let tag = hmac_sha256(derived.as_ref(), raw_structural_key.as_bytes());
    let mut out = String::with_capacity(3 + 32);
    out.push_str("sk:");
    for byte in &tag[..16] {
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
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

/// Deterministic sealing helper accepting an explicit 96-bit nonce (used for test vectors).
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
    let aad = canonical_aad(SEAL_VERSION, grant, id, kind, seq, structural_key);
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
    let aad = canonical_aad(
        envelope.v,
        &envelope.grant,
        &envelope.id,
        &envelope.kind,
        envelope.seq,
        &envelope.structural_key,
    );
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

/// SHA-256 hex digest of a canonical AAD (useful for diagnostics without exposing contents).
pub fn aad_sha256_hex(
    version: u8,
    grant: &str,
    id: &str,
    kind: &str,
    seq: u64,
    structural_key: &str,
) -> String {
    format!(
        "{:x}",
        Sha256::digest(canonical_aad(version, grant, id, kind, seq, structural_key,))
    )
}

/// Returns the sibling advisory lock path (`seq-ledger.lock`) for `ledger_path`.
pub fn ledger_lock_path(ledger_path: &Path) -> PathBuf {
    ledger_path.with_extension("lock")
}

struct LedgerLockGuard(std::fs::File);

impl Drop for LedgerLockGuard {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

/// Executes `f` while holding an exclusive advisory OS file lock (`flock` on Unix / `LockFileEx`
/// on Windows) on the sibling `.lock` file next to `ledger_path`.
pub fn with_ledger_lock<T, F>(ledger_path: &Path, f: F) -> Result<T, PushSealError>
where
    F: FnOnce() -> Result<T, PushSealError>,
{
    let lock_path = ledger_lock_path(ledger_path);
    if let Some(parent) = lock_path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| PushSealError::Storage(e.to_string()))?;
    }
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.mode(0o600);
    }
    let file = opts
        .open(&lock_path)
        .map_err(|e| PushSealError::Storage(e.to_string()))?;
    loop {
        match file.lock() {
            Ok(()) => break,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(PushSealError::Storage(e.to_string())),
        }
    }
    let _guard = LedgerLockGuard(file);
    f()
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

    /// Rejects `seq <= floor` (when `floor > 0`) or any `id` already seen in the recent-ID window.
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

    /// Atomically persists the ledger to `path` (unique sibling temp file + rename).
    pub fn save_to_path(&self, path: &Path) -> Result<(), PushSealError> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| PushSealError::Storage(e.to_string()))?;
        }
        let bytes = serde_json::to_vec(self).map_err(|e| PushSealError::Storage(e.to_string()))?;
        let counter = LEDGER_TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let file_name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("seq-ledger.json");
        let tmp_name = format!(".{file_name}.tmp.{}.{counter}", std::process::id());
        let tmp = match path.parent() {
            Some(parent) => parent.join(tmp_name),
            None => PathBuf::from(tmp_name),
        };
        std::fs::write(&tmp, &bytes).map_err(|e| PushSealError::Storage(e.to_string()))?;
        if let Err(e) = std::fs::rename(&tmp, path) {
            let _ = std::fs::remove_file(&tmp);
            return Err(PushSealError::Storage(e.to_string()));
        }
        Ok(())
    }
}

/// Generates the canonical deterministic JSON test vector fixture using the fixed master key,
/// nonce, metadata, and plaintext.
pub fn build_deterministic_test_vector() -> serde_json::Value {
    let master_key: [u8; KEY_LEN] = core::array::from_fn(|i| i as u8);
    let nonce: [u8; NONCE_LEN] = core::array::from_fn(|i| i as u8);
    let derived = derive_default_push_key(&master_key);
    let grant = "dev-grant-01";
    let id = "notif-0001";
    let kind = "decision";
    let seq = 42u64;
    let skey = structural_key(kind, "sess-abc", "tool_approval");
    let plaintext = r#"{"agent_id":"sess-abc","state":"decision","title":"Decision needed","body":"Agent needs approval"}"#;
    let env = seal_push_envelope_with_nonce(
        &master_key,
        grant,
        id,
        kind,
        seq,
        &skey,
        &nonce,
        plaintext.as_bytes(),
    )
    .expect("deterministic vector must seal");
    serde_json::json!({
        "v": env.v,
        "master_key_b64url": URL_SAFE_NO_PAD.encode(master_key),
        "derived_key_b64url": URL_SAFE_NO_PAD.encode(derived.as_ref()),
        "grant": env.grant,
        "id": env.id,
        "kind": env.kind,
        "seq": env.seq,
        "structural_key": env.structural_key,
        "nonce_b64url": env.nonce,
        "ct_b64url": env.ct,
        "plaintext": plaintext,
    })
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

        let mut tampered_grant = envelope.clone();
        tampered_grant.grant = "grant-2".to_string();
        assert_eq!(
            unseal_push_envelope(&key, &tampered_grant),
            Err(PushSealError::AuthFailed)
        );

        let mut tampered_id = envelope.clone();
        tampered_id.id = "msg-2".to_string();
        assert_eq!(
            unseal_push_envelope(&key, &tampered_id),
            Err(PushSealError::AuthFailed)
        );

        let mut tampered_seq = envelope.clone();
        tampered_seq.seq = 2;
        assert_eq!(
            unseal_push_envelope(&key, &tampered_seq),
            Err(PushSealError::AuthFailed)
        );

        let mut tampered_skey = envelope.clone();
        tampered_skey.structural_key = "decision:other:a".to_string();
        assert_eq!(
            unseal_push_envelope(&key, &tampered_skey),
            Err(PushSealError::AuthFailed)
        );

        let mut tampered_v = envelope.clone();
        tampered_v.v = 2;
        assert_eq!(
            unseal_push_envelope(&key, &tampered_v),
            Err(PushSealError::UnsupportedVersion(2))
        );
        // Also verify version byte is cryptographically bound into the AEAD AAD itself.
        let derived = derive_default_push_key(&key);
        let cipher = Aes256Gcm::new_from_slice(derived.as_ref()).unwrap();
        let nonce_bytes = URL_SAFE_NO_PAD.decode(&envelope.nonce).unwrap();
        let ct_bytes = URL_SAFE_NO_PAD.decode(&envelope.ct).unwrap();
        let v2_aad = canonical_aad(
            2,
            &envelope.grant,
            &envelope.id,
            &envelope.kind,
            envelope.seq,
            &envelope.structural_key,
        );
        assert!(cipher
            .decrypt(
                Nonce::from_slice(&nonce_bytes),
                Payload {
                    msg: &ct_bytes,
                    aad: &v2_aad,
                },
            )
            .is_err());

        let mut wrong_key = key;
        wrong_key[0] ^= 0xff;
        assert_eq!(
            unseal_push_envelope(&wrong_key, &envelope),
            Err(PushSealError::AuthFailed)
        );
    }

    #[test]
    fn opaque_structural_key_is_deterministic_and_hides_raw_metadata() {
        let key = test_key();
        let raw = "decision:macbook-pro-sess-secret-42:tool_approval";
        let first = opaque_structural_key(&key, raw);
        let second = opaque_structural_key(&key, raw);
        assert_eq!(first, second);
        assert_eq!(first.len(), 35);
        assert!(first.starts_with("sk:"));
        assert!(first[3..]
            .chars()
            .all(|c| c.is_ascii_digit() || matches!(c, 'a'..='f')));
        assert!(!first.contains("macbook"));
        assert!(!first.contains("sess-secret-42"));
        assert!(!first.contains("decision"));
        assert!(!first.contains("tool_approval"));

        // Deterministic golden check against master key 0..32.
        assert_eq!(
            opaque_structural_key(&key, "decision:sess-abc:tool_approval"),
            "sk:830e0a6a7bf4ab4593226184cc5b19ee"
        );

        let mut other_key = key;
        other_key[0] ^= 0x01;
        assert_ne!(opaque_structural_key(&other_key, raw), first);
        assert_ne!(
            opaque_structural_key(&key, "decision:other:tool_approval"),
            first
        );
    }

    #[test]
    fn with_ledger_lock_creates_sibling_lock_and_persists_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("seq-ledger.json");
        with_ledger_lock(&path, || {
            let mut ledger = SeqLedger::load_from_path(&path)?;
            ledger.record("grant-a", 11, "id-11");
            ledger.save_to_path(&path)
        })
        .unwrap();
        assert!(ledger_lock_path(&path).exists());
        assert_eq!(
            ledger_lock_path(&path).file_name().and_then(|n| n.to_str()),
            Some("seq-ledger.lock")
        );
        let loaded = SeqLedger::load_from_path(&path).unwrap();
        assert_eq!(loaded.floor("grant-a"), 11);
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

        // Same seq (42) rejected
        assert!(matches!(
            unseal_with_ledger(&key, &env42, &mut ledger),
            Err(PushSealError::ReplayRejected { seq: 42, .. })
        ));

        // Lower seq (41) rejected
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

        // Duplicate id with higher seq rejected
        let env43_dup = seal_push_envelope(
            &key,
            "grant-1",
            "msg-42",
            "decision",
            43,
            "decision:s:a",
            br#"{"seq":43}"#,
        )
        .unwrap();
        assert!(matches!(
            unseal_with_ledger(&key, &env43_dup, &mut ledger),
            Err(PushSealError::ReplayRejected { seq: 43, .. })
        ));

        // Reset grant after re-pair/rotation accepts fresh seq = 1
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
        assert!(loaded.check("grant-a", 8, "id-7").is_err());
        assert!(loaded.check("grant-a", 8, "id-8").is_ok());
    }

    #[test]
    fn deterministic_vector_round_trips_and_matches_schema() {
        let vector = build_deterministic_test_vector();
        let fixture: serde_json::Value =
            serde_json::from_str(PUSH_SEAL_TEST_VECTOR_JSON).expect("fixture parses as JSON");
        assert_eq!(
            fixture["derived_key_b64url"], vector["derived_key_b64url"],
            "PUSH_SEAL_TEST_VECTOR_JSON derived_key_b64url must match build_deterministic_test_vector()"
        );
        assert_eq!(
            fixture["ct_b64url"], vector["ct_b64url"],
            "PUSH_SEAL_TEST_VECTOR_JSON ct_b64url must match build_deterministic_test_vector()"
        );
        assert_eq!(fixture, vector);
        let master_key = decode_key_b64(vector["master_key_b64url"].as_str().unwrap()).unwrap();
        let env = SealedEnvelope {
            v: vector["v"].as_u64().unwrap() as u8,
            grant: vector["grant"].as_str().unwrap().to_string(),
            id: vector["id"].as_str().unwrap().to_string(),
            kind: vector["kind"].as_str().unwrap().to_string(),
            seq: vector["seq"].as_u64().unwrap(),
            structural_key: vector["structural_key"].as_str().unwrap().to_string(),
            nonce: vector["nonce_b64url"].as_str().unwrap().to_string(),
            ct: vector["ct_b64url"].as_str().unwrap().to_string(),
        };
        let decrypted = unseal_push_envelope(&master_key, &env).expect("vector decrypts");
        assert_eq!(
            std::str::from_utf8(&decrypted).unwrap(),
            vector["plaintext"].as_str().unwrap()
        );
        // Domain separation check: different HKDF info yields a different key.
        let other = derive_push_key(master_key.as_ref(), &[], b"ferryx-secret-seal-v1");
        assert_ne!(
            derive_default_push_key(&master_key).as_ref(),
            other.as_ref()
        );
    }
}
