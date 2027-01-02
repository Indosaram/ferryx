//! Encrypted WebAuthn Passkey store using Ed25519 (COSE algorithm `-8` / EdDSA) and AES-256-GCM.
//!
//! Private signing keys are encrypted at rest in `<data>/browser/vault-passkeys.json` using the
//! vault's [`VaultCiphertextPurpose::PasskeyPrivateKey`] envelope with AAD bound to
//! `(id, rp_id, origin, credential_id)`. Private keys are always held inside [`Zeroizing`] and
//! never appear in [`PasskeySummary`], logs, or error strings.

use std::fmt;
use std::path::{Path, PathBuf};

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use rand::RngCore;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use zeroize::{Zeroize, ZeroizeOnDrop, Zeroizing};

use super::crypto::{
    decrypt_record, encrypt_record, VaultCiphertextEnvelope, VaultCiphertextPurpose,
    VaultCryptoError, VaultKey, VaultKeyVersion,
};
use super::keystore::KeyStore;
use super::origin::{canonicalize_origin, origin_of_page, CredentialOrigin};
use super::store::{now_ms, write_durably, StoreFileLock, VaultError};

/// Filename of the encrypted passkey store under `<data>/browser/`.
pub const PASSKEY_STORE_FILE: &str = "vault-passkeys.json";
const PASSKEY_STORE_VERSION: u32 = 1;
const CREDENTIAL_ID_LEN: usize = 32;
const ED25519_KEY_LEN: usize = 32;
/// WebAuthn Authenticator Data flags: User Present (0x01) | User Verified (0x04).
const WEBAUTHN_FLAGS_UP_UV: u8 = 0x05;

/// Multi-label public suffixes and multi-tenant shared-hosting suffixes that must never be
/// accepted as a standalone WebAuthn `rp_id`. Mirrors `grants::MULTI_LABEL_PUBLIC_SUFFIXES`
/// and extends it with additional shared hosting & ccTLD suffixes.
const MULTI_LABEL_PUBLIC_SUFFIXES: &[&str] = &[
    // Country-code registries not covered by the `<generic>.<cc>` rule below.
    "ltd.uk",
    "plc.uk",
    "me.uk",
    "nhs.uk",
    "police.uk",
    "sch.uk",
    "ne.jp",
    "or.jp",
    "go.jp",
    "ad.jp",
    "ed.jp",
    "gr.jp",
    "lg.jp",
    "ne.kr",
    "or.kr",
    "go.kr",
    "re.kr",
    "pe.kr",
    "hs.kr",
    "ms.kr",
    "es.kr",
    "sc.kr",
    "kg.kr",
    "id.au",
    "asn.au",
    "csiro.au",
    "net.nz",
    "gen.nz",
    "school.nz",
    "govt.nz",
    "idv.tw",
    "firm.in",
    "ind.in",
    "gen.in",
    "res.in",
    // Multi-tenant shared hosting suffixes where each subdomain belongs to a different tenant.
    "github.io",
    "gitlab.io",
    "githubusercontent.com",
    "pages.dev",
    "workers.dev",
    "vercel.app",
    "netlify.app",
    "netlify.com",
    "herokuapp.com",
    "appspot.com",
    "web.app",
    "firebaseapp.com",
    "blogspot.com",
    "cloudfront.net",
    "amazonaws.com",
    "s3.amazonaws.com",
    "googleapis.com",
    "azurewebsites.net",
    "azurestaticapps.net",
    "cloudapp.net",
    "fly.dev",
    "onrender.com",
    "railway.app",
    "ngrok.io",
    "ngrok-free.app",
    "ngrok.app",
    "glitch.me",
    "repl.co",
    "replit.dev",
    "surge.sh",
    "now.sh",
    "deno.dev",
    "r2.dev",
    "trycloudflare.com",
    "readthedocs.io",
    "bitbucket.io",
    "wordpress.com",
    "tumblr.com",
    "myshopify.com",
    "azureedge.net",
    "web.core.windows.net",
    "run.app",
    "cloudfunctions.net",
];

/// Second-level labels country-code registries sell names under (`co.uk`, `com.au`, `co.il`,
/// `com.ar`, `gov.au`, `edu.au`, `com.tr`, `com.my`, `co.id`, ...).
const GENERIC_SECOND_LEVEL_LABELS: &[&str] = &[
    "ac", "co", "com", "edu", "gob", "gov", "mil", "net", "nic", "nom", "org",
];

fn is_public_suffix(domain: &str) -> bool {
    let mut labels = domain.rsplit('.');
    let (Some(tld), Some(second)) = (labels.next(), labels.next()) else {
        return true;
    };
    if labels.next().is_none()
        && tld.len() == 2
        && tld.bytes().all(|b| b.is_ascii_alphabetic())
        && GENERIC_SECOND_LEVEL_LABELS.contains(&second)
    {
        return true;
    }
    MULTI_LABEL_PUBLIC_SUFFIXES.contains(&domain)
}

/// Cryptographic algorithm for a stored passkey credential.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum PasskeyAlgorithm {
    /// Ed25519 (COSE algorithm identifier `-8`, EdDSA).
    #[default]
    Ed25519,
}

impl PasskeyAlgorithm {
    /// IANA COSE algorithm identifier.
    pub const fn cose_id(self) -> i32 {
        match self {
            Self::Ed25519 => -8,
        }
    }
}

/// Typed passkey errors. Never includes private key material.
#[derive(Debug, thiserror::Error)]
pub enum PasskeyError {
    #[error("origin is not a secure WebAuthn context (HTTPS or localhost required)")]
    InsecureOrigin,
    #[error("invalid relying party ID")]
    InvalidRpId,
    #[error("relying party ID does not match the page origin")]
    RpIdOriginMismatch,
    #[error("passkey credential not found")]
    NotFound,
    #[error("passkey sign counter overflow")]
    SignCountOverflow,
    #[error("passkey cryptographic operation failed")]
    CryptoFailed,
    #[error("{0}")]
    InvalidArgument(String),
    #[error(transparent)]
    Vault(#[from] VaultError),
}

/// Metadata-only passkey representation safe to expose to UI and callers (never contains private key).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PasskeySummary {
    pub id: String,
    pub rp_id: String,
    pub origin: String,
    pub user_handle: String,
    pub user_name: String,
    pub credential_id: String,
    pub sign_count: u32,
    pub algorithm: PasskeyAlgorithm,
    pub public_key: String,
    pub created_at_ms: i64,
}

/// Full on-disk record metadata + encrypted private key envelope. `Debug` redacts ciphertext via
/// [`VaultCiphertextEnvelope`].
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PasskeyRecord {
    pub id: String,
    pub rp_id: String,
    pub origin: CredentialOrigin,
    pub user_handle: String,
    pub user_name: String,
    pub credential_id: String,
    pub sign_count: u32,
    pub algorithm: PasskeyAlgorithm,
    pub public_key: String,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
    record: VaultCiphertextEnvelope,
}

impl PasskeyRecord {
    /// Projects this record to a metadata-only [`PasskeySummary`].
    pub fn summary(&self) -> PasskeySummary {
        PasskeySummary {
            id: self.id.clone(),
            rp_id: self.rp_id.clone(),
            origin: self.origin.as_str().to_string(),
            user_handle: self.user_handle.clone(),
            user_name: self.user_name.clone(),
            credential_id: self.credential_id.clone(),
            sign_count: self.sign_count,
            algorithm: self.algorithm,
            public_key: self.public_key.clone(),
            created_at_ms: self.created_at_ms,
        }
    }
}

/// Result of signing a WebAuthn authentication assertion.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PasskeyAssertion {
    pub credential_id: String,
    pub user_handle: String,
    pub authenticator_data: Vec<u8>,
    pub signature: Vec<u8>,
    pub sign_count: u32,
}

#[derive(Serialize, Deserialize, Zeroize, ZeroizeOnDrop)]
#[serde(rename_all = "camelCase")]
struct PasskeySecretPayload {
    seed_b64: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct PasskeyStoreFile {
    version: u32,
    key_id: String,
    key_version: VaultKeyVersion,
    records: Vec<PasskeyRecord>,
}

fn is_ip_host(host: &str) -> bool {
    let trimmed = host.trim_start_matches('[').trim_end_matches(']');
    trimmed.parse::<std::net::IpAddr>().is_ok()
}

fn is_loopback_host(host: &str) -> bool {
    host == "localhost" || host.ends_with(".localhost") || host == "127.0.0.1" || host == "[::1]"
}

fn normalize_rp_id(rp_id: &str) -> Result<String, PasskeyError> {
    let normalized = rp_id.trim().to_ascii_lowercase();
    if normalized.is_empty()
        || normalized.len() > 253
        || normalized.starts_with('.')
        || normalized.ends_with('.')
        || normalized.contains("..")
        || normalized.contains('/')
        || normalized.contains(':')
        || normalized.contains('@')
        || normalized
            .bytes()
            .any(|b| !(b.is_ascii_alphanumeric() || b == b'-' || b == b'.'))
    {
        return Err(PasskeyError::InvalidRpId);
    }
    // WebAuthn RP IDs must be valid domain strings, not IP addresses.
    if is_ip_host(&normalized) {
        return Err(PasskeyError::InvalidRpId);
    }
    // Reject bare TLDs (except `localhost`), ccTLD public suffixes, and shared-hosting suffixes.
    if normalized != "localhost" && is_public_suffix(&normalized) {
        return Err(PasskeyError::InvalidRpId);
    }
    for label in normalized.split('.') {
        if label.is_empty()
            || label.len() > 63
            || label.starts_with('-')
            || label.ends_with('-')
        {
            return Err(PasskeyError::InvalidRpId);
        }
    }
    Ok(normalized)
}

/// Validates that `page_url` is a WebAuthn secure context (HTTPS or localhost) and that `rp_id`
/// equals the origin host or is a registrable domain suffix of it per WebAuthn spec.
pub fn rp_id_matches_origin(rp_id: &str, page_url: &str) -> bool {
    validate_rp_id_for_origin(rp_id, page_url).is_ok()
}

/// Validates and canonicalizes `(rp_id, page_url)` for WebAuthn credential creation/assertion.
pub fn validate_rp_id_for_origin(
    rp_id: &str,
    page_url: &str,
) -> Result<(String, CredentialOrigin), PasskeyError> {
    let parsed = url::Url::parse(page_url).map_err(|_| PasskeyError::InsecureOrigin)?;
    let origin = origin_of_page(page_url).map_err(|_| PasskeyError::InsecureOrigin)?;
    let host = parsed
        .host_str()
        .map(str::to_ascii_lowercase)
        .filter(|h| !h.is_empty())
        .ok_or(PasskeyError::InsecureOrigin)?;

    let secure = match parsed.scheme() {
        "https" => true,
        "http" => is_loopback_host(&host),
        _ => false,
    };
    if !secure {
        return Err(PasskeyError::InsecureOrigin);
    }

    let rp_id = normalize_rp_id(rp_id)?;
    if host == rp_id {
        return Ok((rp_id, origin));
    }
    if !is_ip_host(&host) && host.ends_with(&format!(".{rp_id}")) {
        return Ok((rp_id, origin));
    }
    Err(PasskeyError::RpIdOriginMismatch)
}

/// Validates WebAuthn `clientDataJSON` before signing an assertion: must parse as a JSON object
/// with `type == "webauthn.get"` and an `origin` matching `expected_origin`.
fn validate_client_data_json(
    client_data_json: &[u8],
    expected_origin: &CredentialOrigin,
) -> Result<(), PasskeyError> {
    let parsed: serde_json::Value = serde_json::from_slice(client_data_json).map_err(|_| {
        PasskeyError::InvalidArgument("clientDataJSON must be valid UTF-8 JSON".into())
    })?;
    let obj = parsed.as_object().ok_or_else(|| {
        PasskeyError::InvalidArgument("clientDataJSON must be a JSON object".into())
    })?;
    let kind = obj
        .get("type")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default();
    if kind != "webauthn.get" {
        return Err(PasskeyError::InvalidArgument(
            "clientDataJSON.type must be \"webauthn.get\"".into(),
        ));
    }
    let raw_origin = obj
        .get("origin")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| {
            PasskeyError::InvalidArgument("clientDataJSON is missing `origin`".into())
        })?;
    let client_origin = canonicalize_origin(raw_origin)
        .map_err(|_| PasskeyError::InvalidArgument("clientDataJSON.origin is invalid".into()))?;
    if &client_origin != expected_origin {
        return Err(PasskeyError::RpIdOriginMismatch);
    }
    Ok(())
}

/// Verifies an Ed25519 WebAuthn assertion signature against a base64url public key.
pub fn verify_assertion(
    public_key_b64: &str,
    authenticator_data: &[u8],
    client_data_json: &[u8],
    signature_bytes: &[u8],
) -> Result<bool, PasskeyError> {
    let pk_bytes: [u8; ED25519_KEY_LEN] = URL_SAFE_NO_PAD
        .decode(public_key_b64.as_bytes())
        .map_err(|_| PasskeyError::CryptoFailed)?
        .try_into()
        .map_err(|_| PasskeyError::CryptoFailed)?;
    let verifying_key =
        VerifyingKey::from_bytes(&pk_bytes).map_err(|_| PasskeyError::CryptoFailed)?;
    let signature =
        Signature::from_slice(signature_bytes).map_err(|_| PasskeyError::CryptoFailed)?;
    let client_data_hash = Sha256::digest(client_data_json);
    let mut signed_payload = Vec::with_capacity(authenticator_data.len() + 32);
    signed_payload.extend_from_slice(authenticator_data);
    signed_payload.extend_from_slice(&client_data_hash);
    Ok(verifying_key
        .verify_strict(&signed_payload, &signature)
        .is_ok())
}

fn passkey_aad(
    id: &str,
    rp_id: &str,
    origin: &CredentialOrigin,
    credential_id: &str,
) -> Vec<u8> {
    format!(
        "ferryx-vault-passkey-v1:{id}:{rp_id}:{}:{credential_id}",
        origin.as_str()
    )
    .into_bytes()
}

fn corrupted_passkey(error: VaultCryptoError) -> VaultError {
    VaultError::Corrupted(format!(
        "a saved passkey does not decrypt with the key in the OS keystore ({error})"
    ))
}

fn read_passkey_file(path: &Path) -> Result<Option<PasskeyStoreFile>, VaultError> {
    match std::fs::read(path) {
        Ok(bytes) => {
            let file = serde_json::from_slice::<PasskeyStoreFile>(&bytes).map_err(|error| {
                VaultError::Corrupted(format!("{} cannot be read: {error}", path.display()))
            })?;
            if file.version != PASSKEY_STORE_VERSION {
                return Err(VaultError::Corrupted(format!(
                    "unsupported passkey store version {}",
                    file.version
                )));
            }
            Ok(Some(file))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

fn load_passkey_key(
    file: &PasskeyStoreFile,
    keystore: &dyn KeyStore,
) -> Result<VaultKey, VaultError> {
    match keystore.load(&file.key_id)? {
        Some(bytes) => {
            let bytes = Zeroizing::new(bytes);
            VaultKey::from_slice(&bytes, file.key_version).ok_or_else(|| {
                VaultError::Corrupted("the OS keystore holds a malformed passkey vault key".into())
            })
        }
        None if file.records.is_empty() => {
            let key = VaultKey::generate(file.key_version).map_err(corrupted_passkey)?;
            keystore.store(&file.key_id, key.expose())?;
            Ok(key)
        }
        None => Err(VaultError::Corrupted(
            "the passkey vault key is missing from the OS keystore".into(),
        )),
    }
}

fn seal_passkey_seed(
    key: &VaultKey,
    id: &str,
    rp_id: &str,
    origin: &CredentialOrigin,
    credential_id: &str,
    seed: &[u8; ED25519_KEY_LEN],
) -> Result<VaultCiphertextEnvelope, VaultError> {
    let payload = PasskeySecretPayload {
        seed_b64: URL_SAFE_NO_PAD.encode(seed),
    };
    let plaintext = Zeroizing::new(
        serde_json::to_vec(&payload)
            .map_err(|error| VaultError::InvalidArgument(error.to_string()))?,
    );
    encrypt_record(
        &plaintext,
        key,
        VaultCiphertextPurpose::PasskeyPrivateKey,
        &passkey_aad(id, rp_id, origin, credential_id),
    )
    .map_err(|error| VaultError::InvalidArgument(error.to_string()))
}

fn open_passkey_seed(
    record: &PasskeyRecord,
    key: &VaultKey,
) -> Result<Zeroizing<[u8; ED25519_KEY_LEN]>, VaultError> {
    if record.record.purpose != VaultCiphertextPurpose::PasskeyPrivateKey {
        return Err(VaultError::Corrupted(
            "passkey record has unexpected ciphertext purpose".into(),
        ));
    }
    let plaintext = decrypt_record(
        &record.record,
        key,
        &passkey_aad(&record.id, &record.rp_id, &record.origin, &record.credential_id),
    )
    .map_err(corrupted_passkey)?;
    let payload: PasskeySecretPayload = serde_json::from_slice(&plaintext).map_err(|error| {
        VaultError::Corrupted(format!("a saved passkey private key is malformed: {error}"))
    })?;
    let decoded = Zeroizing::new(
        URL_SAFE_NO_PAD
            .decode(payload.seed_b64.as_bytes())
            .map_err(|_| VaultError::Corrupted("a saved passkey private key is malformed".into()))?,
    );
    let seed: [u8; ED25519_KEY_LEN] = decoded
        .as_slice()
        .try_into()
        .map_err(|_| VaultError::Corrupted("a saved passkey seed has invalid length".into()))?;
    Ok(Zeroizing::new(seed))
}

/// Encrypted WebAuthn passkey store backed by the OS keystore.
pub struct PasskeyStore {
    path: PathBuf,
    file: PasskeyStoreFile,
    key: VaultKey,
}

impl fmt::Debug for PasskeyStore {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("PasskeyStore")
            .field("path", &self.path)
            .field("records", &self.file.records.len())
            .field("key", &"[REDACTED]")
            .finish()
    }
}

impl PasskeyStore {
    /// Canonical store path `<data_dir>/browser/vault-passkeys.json`.
    pub fn default_path(data_dir: &Path) -> PathBuf {
        data_dir.join("browser").join(PASSKEY_STORE_FILE)
    }

    /// Opens or initializes `<data_dir>/browser/vault-passkeys.json`.
    pub fn open_in_data_dir(data_dir: &Path, keystore: &dyn KeyStore) -> Result<Self, VaultError> {
        Self::open(&data_dir.join("browser"), keystore)
    }

    /// Opens or initializes `<dir>/vault-passkeys.json`.
    pub fn open(dir: &Path, keystore: &dyn KeyStore) -> Result<Self, VaultError> {
        let path = dir.join(PASSKEY_STORE_FILE);
        let _lock = StoreFileLock::acquire(&path)?;
        let (file, key) = match read_passkey_file(&path)? {
            Some(file) => {
                let key = load_passkey_key(&file, keystore)?;
                (file, key)
            }
            None => {
                let file = PasskeyStoreFile {
                    version: PASSKEY_STORE_VERSION,
                    key_id: format!("passkey-{}", uuid::Uuid::new_v4()),
                    key_version: VaultKeyVersion::new(1),
                    records: Vec::new(),
                };
                let key = VaultKey::generate(file.key_version).map_err(corrupted_passkey)?;
                keystore.store(&file.key_id, key.expose())?;
                (file, key)
            }
        };
        for record in &file.records {
            let _ = open_passkey_seed(record, &key)?;
        }
        let store = Self { path, file, key };
        if !store.path.exists() {
            store.persist_locked()?;
        }
        Ok(store)
    }

    fn reload_locked(&mut self) -> Result<(), VaultError> {
        if let Some(disk_file) = read_passkey_file(&self.path)? {
            if disk_file.key_id != self.file.key_id {
                return Err(VaultError::Corrupted(
                    "passkey store key_id changed unexpectedly on disk".into(),
                ));
            }
            for record in &disk_file.records {
                let _ = open_passkey_seed(record, &self.key)?;
            }
            self.file = disk_file;
        }
        Ok(())
    }

    fn persist_locked(&self) -> Result<(), VaultError> {
        if let Some(dir) = self.path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let bytes = serde_json::to_vec_pretty(&self.file)
            .map_err(|error| VaultError::InvalidArgument(error.to_string()))?;
        let staging = self.path.with_extension("json.tmp");
        write_durably(&self.path, &staging, &bytes)?;
        Ok(())
    }

    /// Creates a new Ed25519 passkey credential for `(rp_id, origin, user_handle, user_name)`.
    pub fn create_credential(
        &mut self,
        rp_id: &str,
        origin: &str,
        user_handle: &[u8],
        user_name: &str,
    ) -> Result<PasskeySummary, PasskeyError> {
        let mut seed = Zeroizing::new([0u8; ED25519_KEY_LEN]);
        rand::rngs::OsRng
            .try_fill_bytes(seed.as_mut())
            .map_err(|_| PasskeyError::CryptoFailed)?;
        let mut cred_bytes = [0u8; CREDENTIAL_ID_LEN];
        rand::rngs::OsRng
            .try_fill_bytes(&mut cred_bytes)
            .map_err(|_| PasskeyError::CryptoFailed)?;
        self.create_credential_with_material(
            rp_id,
            origin,
            user_handle,
            user_name,
            &cred_bytes,
            &seed,
        )
    }

    /// Creates a passkey credential from explicit seed and credential ID bytes (used for
    /// deterministic test vectors; validates RP ID / origin identically to [`Self::create_credential`]).
    pub fn create_credential_with_material(
        &mut self,
        rp_id: &str,
        origin: &str,
        user_handle: &[u8],
        user_name: &str,
        credential_id_bytes: &[u8],
        seed: &[u8; ED25519_KEY_LEN],
    ) -> Result<PasskeySummary, PasskeyError> {
        let canonical = canonicalize_origin(origin)
            .map_err(|_| PasskeyError::InsecureOrigin)?;
        let (rp_id, verified_origin) = validate_rp_id_for_origin(rp_id, canonical.as_str())?;
        if user_handle.is_empty() || user_handle.len() > 64 {
            return Err(PasskeyError::InvalidArgument(
                "user_handle must be 1..=64 bytes".into(),
            ));
        }
        let user_name = user_name.trim();
        if user_name.is_empty() || user_name.len() > 256 {
            return Err(PasskeyError::InvalidArgument(
                "user_name must be 1..=256 bytes".into(),
            ));
        }
        if credential_id_bytes.is_empty() || credential_id_bytes.len() > 1024 {
            return Err(PasskeyError::InvalidArgument(
                "credential_id must be 1..=1024 bytes".into(),
            ));
        }

        let signing_key = SigningKey::from_bytes(seed);
        let public_key = URL_SAFE_NO_PAD.encode(signing_key.verifying_key().to_bytes());
        drop(signing_key);

        let id = uuid::Uuid::new_v4().to_string();
        let credential_id = URL_SAFE_NO_PAD.encode(credential_id_bytes);
        let user_handle_b64 = URL_SAFE_NO_PAD.encode(user_handle);
        let envelope = seal_passkey_seed(
            &self.key,
            &id,
            &rp_id,
            &verified_origin,
            &credential_id,
            seed,
        )?;
        let now = now_ms();

        // Replace an existing passkey for the same (rp_id, user_handle), per WebAuthn discoverable
        // credential semantics, or append a new record.
        let record = PasskeyRecord {
            id,
            rp_id: rp_id.clone(),
            origin: verified_origin,
            user_handle: user_handle_b64.clone(),
            user_name: user_name.to_string(),
            credential_id,
            sign_count: 0,
            algorithm: PasskeyAlgorithm::Ed25519,
            public_key,
            created_at_ms: now,
            updated_at_ms: now,
            record: envelope,
        };
        let _lock = StoreFileLock::acquire(&self.path).map_err(VaultError::Io)?;
        self.reload_locked()?;
        let summary = record.summary();
        let previous = self.file.records.clone();
        self.file
            .records
            .retain(|existing| !(existing.rp_id == rp_id && existing.user_handle == user_handle_b64));
        self.file.records.push(record);
        if let Err(error) = self.persist_locked() {
            self.file.records = previous;
            return Err(error.into());
        }
        Ok(summary)
    }

    /// Signs a WebAuthn assertion for `(credential_id, rp_id, page_url)`, monotonically
    /// incrementing and persisting `sign_count` under a sidecar file lock after reloading from
    /// disk and validating `client_data_json` (`type == "webauthn.get"` and origin match).
    pub fn sign_assertion(
        &mut self,
        credential_id: &str,
        rp_id: &str,
        page_url: &str,
        client_data_json: &[u8],
    ) -> Result<PasskeyAssertion, PasskeyError> {
        let (normalized_rp_id, expected_origin) = validate_rp_id_for_origin(rp_id, page_url)?;
        validate_client_data_json(client_data_json, &expected_origin)?;

        let _lock = StoreFileLock::acquire(&self.path).map_err(VaultError::Io)?;
        self.reload_locked()?;

        let index = self
            .file
            .records
            .iter()
            .position(|record| {
                record.credential_id == credential_id && record.rp_id == normalized_rp_id
            })
            .ok_or(PasskeyError::NotFound)?;

        let seed = open_passkey_seed(&self.file.records[index], &self.key)?;
        let next_count = self.file.records[index]
            .sign_count
            .checked_add(1)
            .ok_or(PasskeyError::SignCountOverflow)?;

        let prev_count = self.file.records[index].sign_count;
        let prev_updated = self.file.records[index].updated_at_ms;
        self.file.records[index].sign_count = next_count;
        self.file.records[index].updated_at_ms = now_ms().max(prev_updated + 1);
        if let Err(error) = self.persist_locked() {
            self.file.records[index].sign_count = prev_count;
            self.file.records[index].updated_at_ms = prev_updated;
            return Err(error.into());
        }

        // Authenticator data: rpIdHash (32) || flags (1) || signCount (4, big-endian) = 37 bytes.
        let rp_id_hash = Sha256::digest(normalized_rp_id.as_bytes());
        let mut authenticator_data = Vec::with_capacity(37);
        authenticator_data.extend_from_slice(&rp_id_hash);
        authenticator_data.push(WEBAUTHN_FLAGS_UP_UV);
        authenticator_data.extend_from_slice(&next_count.to_be_bytes());

        let client_data_hash = Sha256::digest(client_data_json);
        let mut to_sign = Vec::with_capacity(authenticator_data.len() + 32);
        to_sign.extend_from_slice(&authenticator_data);
        to_sign.extend_from_slice(&client_data_hash);

        let signing_key = SigningKey::from_bytes(&*seed);
        let signature = signing_key.sign(&to_sign).to_bytes().to_vec();
        drop(signing_key);

        Ok(PasskeyAssertion {
            credential_id: self.file.records[index].credential_id.clone(),
            user_handle: self.file.records[index].user_handle.clone(),
            authenticator_data,
            signature,
            sign_count: next_count,
        })
    }

    /// Lists all stored passkeys as metadata-only summaries (newest first).
    pub fn list(&self) -> Vec<PasskeySummary> {
        let mut items: Vec<PasskeySummary> =
            self.file.records.iter().map(PasskeyRecord::summary).collect();
        items.sort_by(|a, b| {
            b.created_at_ms
                .cmp(&a.created_at_ms)
                .then_with(|| a.id.cmp(&b.id))
        });
        items
    }

    /// Lists passkeys whose `rp_id` is valid for `page_url` (metadata only).
    pub fn list_for_origin(&self, page_url: &str) -> Vec<PasskeySummary> {
        let mut items: Vec<PasskeySummary> = self
            .file
            .records
            .iter()
            .filter(|record| rp_id_matches_origin(&record.rp_id, page_url))
            .map(PasskeyRecord::summary)
            .collect();
        items.sort_by(|a, b| {
            b.created_at_ms
                .cmp(&a.created_at_ms)
                .then_with(|| a.id.cmp(&b.id))
        });
        items
    }

    /// Lists passkeys matching an explicit `(rp_id, page_url)` after RP ID validation.
    pub fn list_for_rp(
        &self,
        rp_id: &str,
        page_url: &str,
    ) -> Result<Vec<PasskeySummary>, PasskeyError> {
        let (normalized_rp_id, _) = validate_rp_id_for_origin(rp_id, page_url)?;
        let mut items: Vec<PasskeySummary> = self
            .file
            .records
            .iter()
            .filter(|record| record.rp_id == normalized_rp_id)
            .map(PasskeyRecord::summary)
            .collect();
        items.sort_by(|a, b| {
            b.created_at_ms
                .cmp(&a.created_at_ms)
                .then_with(|| a.id.cmp(&b.id))
        });
        Ok(items)
    }

    /// Deletes a passkey by record `id`.
    pub fn delete(&mut self, id: &str) -> Result<(), VaultError> {
        let _lock = StoreFileLock::acquire(&self.path)?;
        self.reload_locked()?;
        let index = self
            .file
            .records
            .iter()
            .position(|record| record.id == id)
            .ok_or_else(|| VaultError::NotFound(id.to_string()))?;
        let removed = self.file.records.remove(index);
        if let Err(error) = self.persist_locked() {
            self.file.records.insert(index, removed);
            return Err(error);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::browser::vault::keystore::MemoryKeyStore;

    #[test]
    fn rp_id_validation_enforces_webauthn_https_localhost_and_suffix_rules() {
        // Exact HTTPS and registrable suffix.
        assert!(rp_id_matches_origin("example.com", "https://example.com/login"));
        assert!(rp_id_matches_origin(
            "example.com",
            "https://auth.example.com/webauthn"
        ));
        assert!(rp_id_matches_origin(
            "auth.example.com",
            "https://auth.example.com:8443/"
        ));
        // Localhost allowed over http.
        assert!(rp_id_matches_origin("localhost", "http://localhost:3000/"));
        assert!(rp_id_matches_origin("localhost", "http://app.localhost:8080/"));

        // Non-localhost HTTP must be rejected.
        assert!(!rp_id_matches_origin("example.com", "http://example.com/"));
        // Lookalike / unrelated hosts must be rejected.
        assert!(!rp_id_matches_origin(
            "example.com",
            "https://evilexample.com/"
        ));
        assert!(!rp_id_matches_origin(
            "example.com",
            "https://example.com.evil.test/"
        ));
        assert!(!rp_id_matches_origin(
            "sub.example.com",
            "https://example.com/"
        ));
        // Public suffixes / shared-hosting suffixes / bare TLDs / IPs must be rejected.
        for suffix in [
            "com",
            "co.uk",
            "ltd.uk",
            "nhs.uk",
            "co.il",
            "com.ar",
            "gov.au",
            "edu.au",
            "com.tr",
            "com.my",
            "co.id",
            "github.io",
            "vercel.app",
            "netlify.app",
            "pages.dev",
            "workers.dev",
            "herokuapp.com",
            "appspot.com",
            "web.app",
            "firebaseapp.com",
            "s3.amazonaws.com",
            "azurewebsites.net",
            "cloudfront.net",
            "fly.dev",
            "myshopify.com",
            "onrender.com",
            "railway.app",
            "glitch.me",
            "r2.dev",
            "amazonaws.com",
            "googleapis.com",
        ] {
            assert!(
                !rp_id_matches_origin(suffix, &format!("https://tenant.{suffix}/")),
                "public/shared suffix `{suffix}` must be rejected as rp_id"
            );
        }
        // A tenant registrable domain below a shared-hosting suffix stays valid.
        assert!(rp_id_matches_origin(
            "tenant.github.io",
            "https://tenant.github.io/login"
        ));
        assert!(rp_id_matches_origin(
            "tenant.github.io",
            "https://app.tenant.github.io/login"
        ));
        assert!(!rp_id_matches_origin("127.0.0.1", "http://127.0.0.1:8080/"));
        assert!(!rp_id_matches_origin("", "https://example.com/"));
        assert!(!rp_id_matches_origin("example.com", "about:blank"));
    }

    #[test]
    fn passkey_lifecycle_encrypts_private_key_signs_deterministically_and_increments_counter() {
        let dir = tempfile::tempdir().unwrap();
        let keystore = MemoryKeyStore::default();
        let mut store = PasskeyStore::open_in_data_dir(dir.path(), &keystore).unwrap();

        let seed = [0x42u8; ED25519_KEY_LEN];
        let cred_id_raw = [0x11u8; CREDENTIAL_ID_LEN];
        let summary = store
            .create_credential_with_material(
                "example.com",
                "https://login.example.com",
                b"user-42",
                "ada@example.com",
                &cred_id_raw,
                &seed,
            )
            .unwrap();
        assert_eq!(summary.rp_id, "example.com");
        assert_eq!(summary.origin, "https://login.example.com");
        assert_eq!(summary.sign_count, 0);
        assert_eq!(summary.algorithm, PasskeyAlgorithm::Ed25519);
        assert_eq!(summary.algorithm.cose_id(), -8);

        // On-disk JSON uses `passkey_private_key` purpose and never leaks the raw seed.
        let disk_path = PasskeyStore::default_path(dir.path());
        let raw = std::fs::read_to_string(&disk_path).unwrap();
        assert!(raw.contains("\"passkey_private_key\""));
        assert!(!raw.contains(&URL_SAFE_NO_PAD.encode(seed)));

        // Metadata listing matches subdomain and apex, rejects unrelated sites, and contains no private key.
        assert_eq!(
            store.list_for_origin("https://app.example.com/dashboard").len(),
            1
        );
        assert!(store.list_for_origin("https://other.test/").is_empty());
        assert!(store.list_for_origin("http://login.example.com/").is_empty());

        // Sign two assertions: sign_count increments monotonically and both signatures verify.
        let client_data = br#"{"type":"webauthn.get","challenge":"abc","origin":"https://app.example.com"}"#;
        let first = store
            .sign_assertion(
                &summary.credential_id,
                "example.com",
                "https://app.example.com/login",
                client_data,
            )
            .unwrap();
        assert_eq!(first.sign_count, 1);
        assert_eq!(first.authenticator_data.len(), 37);
        assert_eq!(
            &first.authenticator_data[33..37],
            &1u32.to_be_bytes()
        );
        assert!(verify_assertion(
            &summary.public_key,
            &first.authenticator_data,
            client_data,
            &first.signature
        )
        .unwrap());

        let client_data_second =
            br#"{"type":"webauthn.get","challenge":"def","origin":"https://example.com"}"#;
        let second = store
            .sign_assertion(
                &summary.credential_id,
                "example.com",
                "https://example.com/login",
                client_data_second,
            )
            .unwrap();
        assert_eq!(second.sign_count, 2);
        assert_ne!(first.signature, second.signature);
        assert!(verify_assertion(
            &summary.public_key,
            &second.authenticator_data,
            client_data_second,
            &second.signature
        )
        .unwrap());
        // Tampered client data fails verification.
        assert!(!verify_assertion(
            &summary.public_key,
            &second.authenticator_data,
            b"tampered",
            &second.signature
        )
        .unwrap());

        // clientDataJSON with mismatched origin, wrong type, or invalid JSON must be refused.
        assert!(matches!(
            store.sign_assertion(
                &summary.credential_id,
                "example.com",
                "https://example.com/login",
                client_data // origin is https://app.example.com, not https://example.com
            ),
            Err(PasskeyError::RpIdOriginMismatch)
        ));
        assert!(matches!(
            store.sign_assertion(
                &summary.credential_id,
                "example.com",
                "https://example.com/login",
                br#"{"type":"webauthn.create","challenge":"x","origin":"https://example.com"}"#
            ),
            Err(PasskeyError::InvalidArgument(_))
        ));
        assert!(matches!(
            store.sign_assertion(
                &summary.credential_id,
                "example.com",
                "https://example.com/login",
                b"not-json"
            ),
            Err(PasskeyError::InvalidArgument(_))
        ));

        // Cross-origin assertion must be refused.
        assert!(matches!(
            store.sign_assertion(
                &summary.credential_id,
                "example.com",
                "https://evil.test/",
                client_data
            ),
            Err(PasskeyError::RpIdOriginMismatch)
        ));

        // Concurrent-handle monotonicity: a second handle opened before `store` signs reloads
        // under lock before incrementing `sign_count`, so counters never regress or duplicate.
        let mut handle_a = PasskeyStore::open_in_data_dir(dir.path(), &keystore).unwrap();
        let mut handle_b = PasskeyStore::open_in_data_dir(dir.path(), &keystore).unwrap();
        let third = handle_a
            .sign_assertion(
                &summary.credential_id,
                "example.com",
                "https://example.com/login",
                client_data_second,
            )
            .unwrap();
        let fourth = handle_b
            .sign_assertion(
                &summary.credential_id,
                "example.com",
                "https://example.com/login",
                client_data_second,
            )
            .unwrap();
        assert_eq!(third.sign_count, 3);
        assert_eq!(fourth.sign_count, 4);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&disk_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "passkey store file must be owner-only 0600");
        }

        // Reopen persists incremented sign_count.
        let mut reopened = PasskeyStore::open_in_data_dir(dir.path(), &keystore).unwrap();
        assert_eq!(reopened.list()[0].sign_count, 4);
        reopened.delete(&summary.id).unwrap();
        assert!(reopened.list().is_empty());
    }

    #[test]
    fn passkey_store_rejects_tampered_aad_on_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let keystore = MemoryKeyStore::default();
        let mut store = PasskeyStore::open_in_data_dir(dir.path(), &keystore).unwrap();
        store
            .create_credential("example.com", "https://example.com", b"u1", "ada")
            .unwrap();

        let disk_path = PasskeyStore::default_path(dir.path());
        let raw = std::fs::read_to_string(&disk_path).unwrap();
        let mut tampered: serde_json::Value = serde_json::from_str(&raw).unwrap();
        tampered["records"][0]["rpId"] = serde_json::json!("evil.test");
        std::fs::write(&disk_path, serde_json::to_vec_pretty(&tampered).unwrap()).unwrap();

        assert!(matches!(
            PasskeyStore::open_in_data_dir(dir.path(), &keystore),
            Err(VaultError::Corrupted(_))
        ));
    }
}
