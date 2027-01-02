//! RFC 6238 TOTP / RFC 4226 HOTP engine, `otpauth://` URI parser, and encrypted sidecar store.
//!
//! Seeds are encrypted at rest in `<data>/browser/vault-totp.json` using the vault's AES-256-GCM
//! [`VaultCiphertextPurpose::TotpSeed`] envelope with AAD bound to `(item_id, origin)`.
//! Secret material and generated codes are wrapped in [`Zeroizing`] and redacted from `Debug`
//! and error strings.

use std::fmt;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256, Sha512};
use zeroize::{Zeroize, ZeroizeOnDrop, Zeroizing};

use super::crypto::{
    decrypt_record, encrypt_record, VaultCiphertextEnvelope, VaultCiphertextPurpose,
    VaultCryptoError, VaultKey, VaultKeyVersion,
};
use super::keystore::KeyStore;
use super::origin::{canonicalize_origin, origin_of_page, CredentialOrigin};
use super::store::{now_ms, write_durably, StoreFileLock, VaultError};

/// Filename of the encrypted TOTP sidecar store under `<data>/browser/`.
pub const TOTP_STORE_FILE: &str = "vault-totp.json";
const TOTP_STORE_VERSION: u32 = 1;
const DEFAULT_TOTP_DIGITS: u32 = 6;
const DEFAULT_TOTP_PERIOD: u64 = 30;
const MIN_TOTP_DIGITS: u32 = 6;
const MAX_TOTP_DIGITS: u32 = 8;
const MAX_TOTP_PERIOD: u64 = 300;
const MAX_SECRET_BYTES: usize = 256;

/// Hash algorithm used by HOTP/TOTP (RFC 6238).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Hash, Serialize, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum TotpAlgorithm {
    #[default]
    Sha1,
    Sha256,
    Sha512,
}

impl TotpAlgorithm {
    /// Parses standard `otpauth://` algorithm names (case-insensitive).
    pub fn parse(value: &str) -> Result<Self, TotpError> {
        match value.trim().to_ascii_uppercase().as_str() {
            "SHA1" | "SHA-1" => Ok(Self::Sha1),
            "SHA256" | "SHA-256" => Ok(Self::Sha256),
            "SHA512" | "SHA-512" => Ok(Self::Sha512),
            _ => Err(TotpError::InvalidUri("unsupported TOTP algorithm")),
        }
    }

    /// Canonical uppercase name for `otpauth://` URIs and metadata.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Sha1 => "SHA1",
            Self::Sha256 => "SHA256",
            Self::Sha512 => "SHA512",
        }
    }
}

/// Typed TOTP errors. Never contains raw seeds or generated OTP codes.
#[derive(Debug, thiserror::Error)]
pub enum TotpError {
    #[error("invalid Base32 TOTP secret")]
    InvalidBase32,
    #[error("TOTP secret is empty or exceeds maximum length")]
    EmptySecret,
    #[error("invalid otpauth URI: {0}")]
    InvalidUri(&'static str),
    #[error("unsupported TOTP digit count {0} (expected 6..=8)")]
    InvalidDigits(u32),
    #[error("unsupported TOTP period {0}s (expected 1..=300)")]
    InvalidPeriod(u64),
    #[error("no TOTP seed registered for this login and origin")]
    NotFound,
    #[error(transparent)]
    Vault(#[from] VaultError),
}

/// Parsed `otpauth://totp/...` configuration. Redacts the secret in `Debug`.
#[derive(Clone, PartialEq, Eq)]
pub struct TotpUri {
    pub issuer: Option<String>,
    pub account: Option<String>,
    pub secret: Zeroizing<Vec<u8>>,
    pub algorithm: TotpAlgorithm,
    pub digits: u32,
    pub period: u64,
}

impl fmt::Debug for TotpUri {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("TotpUri")
            .field("issuer", &self.issuer)
            .field("account", &self.account)
            .field("secret", &"[REDACTED]")
            .field("algorithm", &self.algorithm)
            .field("digits", &self.digits)
            .field("period", &self.period)
            .finish()
    }
}

/// Decodes an RFC 4648 Base32 secret (case-insensitive, ignoring spaces and hyphens).
pub fn decode_base32(input: &str) -> Result<Zeroizing<Vec<u8>>, TotpError> {
    let mut cleaned = Zeroizing::new(Vec::with_capacity(input.len()));
    let mut saw_padding = false;
    for byte in input.bytes() {
        if byte.is_ascii_whitespace() || byte == b'-' {
            continue;
        }
        if byte == b'=' {
            saw_padding = true;
            continue;
        }
        if saw_padding {
            return Err(TotpError::InvalidBase32);
        }
        let val = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a',
            b'2'..=b'7' => byte - b'2' + 26,
            _ => return Err(TotpError::InvalidBase32),
        };
        cleaned.push(val);
    }

    if cleaned.is_empty() {
        return Err(TotpError::EmptySecret);
    }
    // RFC 4648 valid unpadded Base32 lengths mod 8 are 0, 2, 4, 5, 7 (1, 3, 6 have impossible leftovers).
    if matches!(cleaned.len() % 8, 1 | 3 | 6) {
        return Err(TotpError::InvalidBase32);
    }

    let mut out = Zeroizing::new(Vec::with_capacity((cleaned.len() * 5) / 8));
    let mut buffer: u32 = 0;
    let mut bits_left: u32 = 0;
    for &val in cleaned.iter() {
        buffer = (buffer << 5) | u32::from(val);
        bits_left += 5;
        if bits_left >= 8 {
            bits_left -= 8;
            out.push(((buffer >> bits_left) & 0xFF) as u8);
            buffer &= (1u32 << bits_left) - 1;
        }
    }
    // Non-zero unused trailing padding bits indicate malformed Base32.
    if bits_left > 0 && buffer != 0 {
        return Err(TotpError::InvalidBase32);
    }
    if out.is_empty() || out.len() > MAX_SECRET_BYTES {
        return Err(TotpError::EmptySecret);
    }
    Ok(out)
}

/// Pure-Rust RFC 3174 SHA-1 implementation (needed for RFC 6238 SHA-1 TOTP without external `sha1` crate).
fn sha1(data: &[u8]) -> [u8; 20] {
    let mut h0: u32 = 0x6745_2301;
    let mut h1: u32 = 0xEFCD_AB89;
    let mut h2: u32 = 0x98BA_DCFE;
    let mut h3: u32 = 0x1032_5476;
    let mut h4: u32 = 0xC3D2_E1F0;

    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut padded = Zeroizing::new(Vec::with_capacity(data.len() + 72));
    padded.extend_from_slice(data);
    padded.push(0x80);
    while padded.len() % 64 != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());

    let mut w = Zeroizing::new([0u32; 80]);
    for chunk in padded.chunks_exact(64) {
        for (i, word) in chunk.chunks_exact(4).enumerate() {
            w[i] = u32::from_be_bytes([word[0], word[1], word[2], word[3]]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }

        let mut a = h0;
        let mut b = h1;
        let mut c = h2;
        let mut d = h3;
        let mut e = h4;

        for (i, &wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5A82_7999u32),
                20..=39 => (b ^ c ^ d, 0x6ED9_EBA1u32),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1B_BCDC),
                _ => (b ^ c ^ d, 0xCA62_C1D6u32),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }

        h0 = h0.wrapping_add(a);
        h1 = h1.wrapping_add(b);
        h2 = h2.wrapping_add(c);
        h3 = h3.wrapping_add(d);
        h4 = h4.wrapping_add(e);
    }

    let mut out = [0u8; 20];
    out[0..4].copy_from_slice(&h0.to_be_bytes());
    out[4..8].copy_from_slice(&h1.to_be_bytes());
    out[8..12].copy_from_slice(&h2.to_be_bytes());
    out[12..16].copy_from_slice(&h3.to_be_bytes());
    out[16..20].copy_from_slice(&h4.to_be_bytes());
    out
}

fn hash_bytes(algo: TotpAlgorithm, data: &[u8]) -> Zeroizing<Vec<u8>> {
    match algo {
        TotpAlgorithm::Sha1 => Zeroizing::new(sha1(data).to_vec()),
        TotpAlgorithm::Sha256 => Zeroizing::new(Sha256::digest(data).to_vec()),
        TotpAlgorithm::Sha512 => Zeroizing::new(Sha512::digest(data).to_vec()),
    }
}

/// Pure-Rust RFC 2104 HMAC with zeroized key pads for SHA-1, SHA-256, and SHA-512.
fn hmac_digest(algo: TotpAlgorithm, key: &[u8], message: &[u8]) -> Zeroizing<Vec<u8>> {
    let block_size = match algo {
        TotpAlgorithm::Sha1 | TotpAlgorithm::Sha256 => 64usize,
        TotpAlgorithm::Sha512 => 128usize,
    };

    let mut key_block = Zeroizing::new(vec![0u8; block_size]);
    if key.len() > block_size {
        let hashed = hash_bytes(algo, key);
        key_block[..hashed.len()].copy_from_slice(&hashed);
    } else {
        key_block[..key.len()].copy_from_slice(key);
    }

    let mut inner = Zeroizing::new(Vec::with_capacity(block_size + message.len()));
    for &b in key_block.iter() {
        inner.push(b ^ 0x36);
    }
    inner.extend_from_slice(message);
    let inner_hash = hash_bytes(algo, &inner);

    let mut outer = Zeroizing::new(Vec::with_capacity(block_size + inner_hash.len()));
    for &b in key_block.iter() {
        outer.push(b ^ 0x5c);
    }
    outer.extend_from_slice(&inner_hash);
    hash_bytes(algo, &outer)
}

/// Generates an RFC 4226 HOTP code of `digits` (6..=8) for `counter`.
pub fn generate_hotp(
    secret: &[u8],
    counter: u64,
    digits: u32,
    algo: TotpAlgorithm,
) -> Result<Zeroizing<String>, TotpError> {
    if secret.is_empty() || secret.len() > MAX_SECRET_BYTES {
        return Err(TotpError::EmptySecret);
    }
    if !(MIN_TOTP_DIGITS..=MAX_TOTP_DIGITS).contains(&digits) {
        return Err(TotpError::InvalidDigits(digits));
    }

    let mac = hmac_digest(algo, secret, &counter.to_be_bytes());
    let offset = (mac[mac.len() - 1] & 0x0f) as usize;
    let binary = (u32::from(mac[offset] & 0x7f) << 24)
        | (u32::from(mac[offset + 1]) << 16)
        | (u32::from(mac[offset + 2]) << 8)
        | u32::from(mac[offset + 3]);
    let modulo = 10u32.pow(digits);
    let code = binary % modulo;
    Ok(Zeroizing::new(format!(
        "{code:0width$}",
        width = digits as usize
    )))
}

/// Generates an RFC 6238 TOTP code for `unix_secs`.
pub fn generate_totp(
    secret: &[u8],
    unix_secs: u64,
    period: u64,
    digits: u32,
    algo: TotpAlgorithm,
) -> Result<Zeroizing<String>, TotpError> {
    if period == 0 || period > MAX_TOTP_PERIOD {
        return Err(TotpError::InvalidPeriod(period));
    }
    generate_hotp(secret, unix_secs / period, digits, algo)
}

/// Convenience helper that decodes a Base32 secret and computes its RFC 6238 TOTP code.
pub fn generate_totp_base32(
    secret_base32: &str,
    unix_secs: u64,
    period: u64,
    digits: u32,
    algo: TotpAlgorithm,
) -> Result<Zeroizing<String>, TotpError> {
    let secret = decode_base32(secret_base32)?;
    generate_totp(&secret, unix_secs, period, digits, algo)
}

/// Seconds remaining in the current TOTP time step.
pub fn totp_remaining_secs(unix_secs: u64, period: u64) -> u64 {
    if period == 0 {
        return 0;
    }
    period - (unix_secs % period)
}

fn current_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(0)
}

fn percent_decode(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                if let Ok(val) = u8::from_str_radix(hex, 16) {
                    out.push(val);
                    i += 3;
                    continue;
                }
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Parses an `otpauth://totp/...` URI into validated TOTP parameters with a zeroized secret.
pub fn parse_otpauth_uri(uri: &str) -> Result<TotpUri, TotpError> {
    let parsed = url::Url::parse(uri.trim())
        .map_err(|_| TotpError::InvalidUri("malformed otpauth URL"))?;
    if !parsed.scheme().eq_ignore_ascii_case("otpauth") {
        return Err(TotpError::InvalidUri("scheme must be otpauth"));
    }
    match parsed.host_str() {
        Some(host) if host.eq_ignore_ascii_case("totp") => {}
        _ => return Err(TotpError::InvalidUri("only otpauth://totp is supported")),
    }

    let raw_label = parsed.path().trim_start_matches('/');
    let decoded_label = percent_decode(raw_label);
    let (label_issuer, label_account) = match decoded_label.split_once(':') {
        Some((issuer, account)) => (
            (!issuer.trim().is_empty()).then(|| issuer.trim().to_string()),
            (!account.trim().is_empty()).then(|| account.trim().to_string()),
        ),
        None => (
            None,
            (!decoded_label.trim().is_empty()).then(|| decoded_label.trim().to_string()),
        ),
    };

    let mut secret_b32: Option<Zeroizing<String>> = None;
    let mut query_issuer: Option<String> = None;
    let mut algorithm = TotpAlgorithm::Sha1;
    let mut digits = DEFAULT_TOTP_DIGITS;
    let mut period = DEFAULT_TOTP_PERIOD;

    for (key, value) in parsed.query_pairs() {
        match key.to_ascii_lowercase().as_str() {
            "secret" => {
                secret_b32 = Some(Zeroizing::new(value.into_owned()));
            }
            "issuer" => {
                let trimmed = value.trim();
                if !trimmed.is_empty() {
                    query_issuer = Some(trimmed.to_string());
                }
            }
            "algorithm" => {
                algorithm = TotpAlgorithm::parse(&value)?;
            }
            "digits" => {
                digits = value
                    .trim()
                    .parse::<u32>()
                    .map_err(|_| TotpError::InvalidUri("digits must be an integer"))?;
                if !(MIN_TOTP_DIGITS..=MAX_TOTP_DIGITS).contains(&digits) {
                    return Err(TotpError::InvalidDigits(digits));
                }
            }
            "period" => {
                period = value
                    .trim()
                    .parse::<u64>()
                    .map_err(|_| TotpError::InvalidUri("period must be an integer"))?;
                if period == 0 || period > MAX_TOTP_PERIOD {
                    return Err(TotpError::InvalidPeriod(period));
                }
            }
            _ => {}
        }
    }

    let secret_b32 = secret_b32.ok_or(TotpError::InvalidUri("missing secret parameter"))?;
    let secret = decode_base32(&secret_b32)?;
    let issuer = query_issuer.or(label_issuer);

    Ok(TotpUri {
        issuer,
        account: label_account,
        secret,
        algorithm,
        digits,
        period,
    })
}

/// Metadata summary of a stored TOTP seed. Never includes the seed or any generated code.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TotpSummary {
    pub item_id: String,
    pub origin: String,
    pub issuer: Option<String>,
    pub account: Option<String>,
    pub algorithm: TotpAlgorithm,
    pub digits: u32,
    pub period: u64,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Serialize, Deserialize, Zeroize, ZeroizeOnDrop)]
#[serde(rename_all = "camelCase")]
struct TotpSeedPayload {
    secret_b64: String,
    #[zeroize(skip)]
    algorithm: TotpAlgorithm,
    #[zeroize(skip)]
    digits: u32,
    #[zeroize(skip)]
    period: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct StoredTotpEntry {
    item_id: String,
    origin: CredentialOrigin,
    #[serde(default)]
    issuer: Option<String>,
    #[serde(default)]
    account: Option<String>,
    algorithm: TotpAlgorithm,
    digits: u32,
    period: u64,
    created_at: i64,
    updated_at: i64,
    record: VaultCiphertextEnvelope,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct TotpStoreFile {
    version: u32,
    key_id: String,
    key_version: VaultKeyVersion,
    entries: Vec<StoredTotpEntry>,
}

fn totp_aad(item_id: &str, origin: &CredentialOrigin) -> Vec<u8> {
    format!("ferryx-vault-totp-v1:{item_id}:{}", origin.as_str()).into_bytes()
}

fn corrupted_totp(error: VaultCryptoError) -> VaultError {
    VaultError::Corrupted(format!(
        "a saved TOTP seed does not decrypt with the key in the OS keystore ({error})"
    ))
}

fn read_totp_file(path: &Path) -> Result<Option<TotpStoreFile>, VaultError> {
    match std::fs::read(path) {
        Ok(bytes) => {
            let file = serde_json::from_slice::<TotpStoreFile>(&bytes).map_err(|error| {
                VaultError::Corrupted(format!("{} cannot be read: {error}", path.display()))
            })?;
            if file.version != TOTP_STORE_VERSION {
                return Err(VaultError::Corrupted(format!(
                    "unsupported TOTP store version {}",
                    file.version
                )));
            }
            Ok(Some(file))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

fn load_totp_key(file: &TotpStoreFile, keystore: &dyn KeyStore) -> Result<VaultKey, VaultError> {
    match keystore.load(&file.key_id)? {
        Some(bytes) => {
            let bytes = Zeroizing::new(bytes);
            VaultKey::from_slice(&bytes, file.key_version).ok_or_else(|| {
                VaultError::Corrupted("the OS keystore holds a malformed TOTP vault key".into())
            })
        }
        None if file.entries.is_empty() => {
            let key = VaultKey::generate(file.key_version).map_err(corrupted_totp)?;
            keystore.store(&file.key_id, key.expose())?;
            Ok(key)
        }
        None => Err(VaultError::Corrupted(
            "the TOTP vault key is missing from the OS keystore".into(),
        )),
    }
}

fn seal_totp_entry(
    key: &VaultKey,
    item_id: &str,
    origin: &CredentialOrigin,
    secret: &[u8],
    algorithm: TotpAlgorithm,
    digits: u32,
    period: u64,
) -> Result<VaultCiphertextEnvelope, VaultError> {
    let payload = TotpSeedPayload {
        secret_b64: BASE64.encode(secret),
        algorithm,
        digits,
        period,
    };
    let plaintext = Zeroizing::new(
        serde_json::to_vec(&payload)
            .map_err(|error| VaultError::InvalidArgument(error.to_string()))?,
    );
    encrypt_record(
        &plaintext,
        key,
        VaultCiphertextPurpose::TotpSeed,
        &totp_aad(item_id, origin),
    )
    .map_err(|error| VaultError::InvalidArgument(error.to_string()))
}

fn open_totp_entry(
    entry: &StoredTotpEntry,
    key: &VaultKey,
) -> Result<(Zeroizing<Vec<u8>>, TotpAlgorithm, u32, u64), VaultError> {
    if entry.record.purpose != VaultCiphertextPurpose::TotpSeed {
        return Err(VaultError::Corrupted(
            "TOTP record has unexpected ciphertext purpose".into(),
        ));
    }
    let plaintext = decrypt_record(&entry.record, key, &totp_aad(&entry.item_id, &entry.origin))
        .map_err(corrupted_totp)?;
    let payload: TotpSeedPayload = serde_json::from_slice(&plaintext)
        .map_err(|error| VaultError::Corrupted(format!("a saved TOTP seed is malformed: {error}")))?;
    let secret = Zeroizing::new(
        BASE64
            .decode(payload.secret_b64.as_bytes())
            .map_err(|_| VaultError::Corrupted("a saved TOTP seed is malformed".into()))?,
    );
    if secret.is_empty() || secret.len() > MAX_SECRET_BYTES {
        return Err(VaultError::Corrupted(
            "a saved TOTP seed has invalid length".into(),
        ));
    }
    Ok((secret, payload.algorithm, payload.digits, payload.period))
}

/// Encrypted sidecar store persisting TOTP seeds in `<dir>/vault-totp.json` (by default
/// `<data>/browser/vault-totp.json`), keyed by `(item_id, exact origin)`.
pub struct TotpStore {
    path: PathBuf,
    file: TotpStoreFile,
    key: VaultKey,
}

impl fmt::Debug for TotpStore {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("TotpStore")
            .field("path", &self.path)
            .field("entries", &self.file.entries.len())
            .field("key", &"[REDACTED]")
            .finish()
    }
}

impl TotpStore {
    /// Canonical sidecar path `<data_dir>/browser/vault-totp.json`.
    pub fn default_path(data_dir: &Path) -> PathBuf {
        data_dir.join("browser").join(TOTP_STORE_FILE)
    }

    /// Opens the TOTP sidecar store at `<data_dir>/browser/vault-totp.json`.
    pub fn open_in_data_dir(data_dir: &Path, keystore: &dyn KeyStore) -> Result<Self, VaultError> {
        Self::open(&data_dir.join("browser"), keystore)
    }

    /// Opens or initializes `<dir>/vault-totp.json` backed by `keystore`.
    pub fn open(dir: &Path, keystore: &dyn KeyStore) -> Result<Self, VaultError> {
        let path = dir.join(TOTP_STORE_FILE);
        let _lock = StoreFileLock::acquire(&path)?;
        let (file, key) = match read_totp_file(&path)? {
            Some(file) => {
                let key = load_totp_key(&file, keystore)?;
                (file, key)
            }
            None => {
                let file = TotpStoreFile {
                    version: TOTP_STORE_VERSION,
                    key_id: format!("totp-{}", uuid::Uuid::new_v4()),
                    key_version: VaultKeyVersion::new(1),
                    entries: Vec::new(),
                };
                let key = VaultKey::generate(file.key_version).map_err(corrupted_totp)?;
                keystore.store(&file.key_id, key.expose())?;
                (file, key)
            }
        };
        // Verify all stored entries decrypt cleanly on open.
        for entry in &file.entries {
            let _ = open_totp_entry(entry, &key)?;
        }
        let store = Self { path, file, key };
        if !store.path.exists() {
            store.persist_locked()?;
        }
        Ok(store)
    }

    fn reload_locked(&mut self) -> Result<(), VaultError> {
        if let Some(disk_file) = read_totp_file(&self.path)? {
            if disk_file.key_id != self.file.key_id {
                return Err(VaultError::Corrupted(
                    "TOTP store key_id changed unexpectedly on disk".into(),
                ));
            }
            for entry in &disk_file.entries {
                let _ = open_totp_entry(entry, &self.key)?;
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

    fn summary(entry: &StoredTotpEntry) -> TotpSummary {
        TotpSummary {
            item_id: entry.item_id.clone(),
            origin: entry.origin.as_str().to_string(),
            issuer: entry.issuer.clone(),
            account: entry.account.clone(),
            algorithm: entry.algorithm,
            digits: entry.digits,
            period: entry.period,
            created_at: entry.created_at,
            updated_at: entry.updated_at,
        }
    }

    /// Registers or replaces a TOTP seed from an `otpauth://totp/...` URI for `(item_id, origin)`.
    pub fn set_from_uri(
        &mut self,
        item_id: &str,
        origin: &str,
        uri: &str,
    ) -> Result<TotpSummary, TotpError> {
        let parsed = parse_otpauth_uri(uri)?;
        self.set_raw_secret(
            item_id,
            origin,
            &parsed.secret,
            parsed.algorithm,
            parsed.digits,
            parsed.period,
            parsed.issuer,
            parsed.account,
        )
    }

    /// Registers or replaces a Base32 TOTP seed for `(item_id, origin)`.
    #[allow(clippy::too_many_arguments)]
    pub fn set_secret(
        &mut self,
        item_id: &str,
        origin: &str,
        secret_base32: &str,
        algorithm: TotpAlgorithm,
        digits: u32,
        period: u64,
        issuer: Option<String>,
        account: Option<String>,
    ) -> Result<TotpSummary, TotpError> {
        let secret = decode_base32(secret_base32)?;
        self.set_raw_secret(
            item_id, origin, &secret, algorithm, digits, period, issuer, account,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn set_raw_secret(
        &mut self,
        item_id: &str,
        origin: &str,
        secret: &[u8],
        algorithm: TotpAlgorithm,
        digits: u32,
        period: u64,
        issuer: Option<String>,
        account: Option<String>,
    ) -> Result<TotpSummary, TotpError> {
        let item_id = item_id.trim();
        if item_id.is_empty() {
            return Err(TotpError::Vault(VaultError::InvalidArgument(
                "item_id is empty".into(),
            )));
        }
        if secret.is_empty() || secret.len() > MAX_SECRET_BYTES {
            return Err(TotpError::EmptySecret);
        }
        if !(MIN_TOTP_DIGITS..=MAX_TOTP_DIGITS).contains(&digits) {
            return Err(TotpError::InvalidDigits(digits));
        }
        if period == 0 || period > MAX_TOTP_PERIOD {
            return Err(TotpError::InvalidPeriod(period));
        }
        let origin = canonicalize_origin(origin)
            .map_err(|error| TotpError::Vault(VaultError::InvalidArgument(error.to_string())))?;
        let record = seal_totp_entry(&self.key, item_id, &origin, secret, algorithm, digits, period)?;
        let now = now_ms();
        let _lock = StoreFileLock::acquire(&self.path).map_err(VaultError::Io)?;
        self.reload_locked()?;

        if let Some(pos) = self
            .file
            .entries
            .iter()
            .position(|entry| entry.item_id == item_id && entry.origin == origin)
        {
            let previous = self.file.entries[pos].clone();
            self.file.entries[pos].issuer = issuer;
            self.file.entries[pos].account = account;
            self.file.entries[pos].algorithm = algorithm;
            self.file.entries[pos].digits = digits;
            self.file.entries[pos].period = period;
            self.file.entries[pos].updated_at = now.max(previous.updated_at + 1);
            self.file.entries[pos].record = record;
            if let Err(error) = self.persist_locked() {
                self.file.entries[pos] = previous;
                return Err(error.into());
            }
            Ok(Self::summary(&self.file.entries[pos]))
        } else {
            let entry = StoredTotpEntry {
                item_id: item_id.to_string(),
                origin,
                issuer,
                account,
                algorithm,
                digits,
                period,
                created_at: now,
                updated_at: now,
                record,
            };
            self.file.entries.push(entry);
            if let Err(error) = self.persist_locked() {
                self.file.entries.pop();
                return Err(error.into());
            }
            Ok(Self::summary(
                self.file.entries.last().expect("entry was just pushed"),
            ))
        }
    }

    /// True if a TOTP seed exists for `(item_id, exact origin of page_url)`.
    pub fn has_totp(&self, item_id: &str, page_url: &str) -> bool {
        let Ok(origin) = origin_of_page(page_url) else {
            return false;
        };
        self.file
            .entries
            .iter()
            .any(|entry| entry.item_id == item_id && entry.origin == origin)
    }

    /// Metadata-only lookup for `(item_id, exact origin of page_url)`.
    pub fn get_summary(&self, item_id: &str, page_url: &str) -> Option<TotpSummary> {
        let origin = origin_of_page(page_url).ok()?;
        self.file
            .entries
            .iter()
            .find(|entry| entry.item_id == item_id && entry.origin == origin)
            .map(Self::summary)
    }

    /// Lists all TOTP entries (metadata only, newest first).
    pub fn list(&self) -> Vec<TotpSummary> {
        let mut items: Vec<TotpSummary> = self.file.entries.iter().map(Self::summary).collect();
        items.sort_by(|a, b| {
            b.updated_at
                .cmp(&a.updated_at)
                .then_with(|| a.item_id.cmp(&b.item_id))
        });
        items
    }

    /// Lists TOTP entries matching the exact origin of `page_url` (metadata only).
    pub fn list_for_origin(&self, page_url: &str) -> Vec<TotpSummary> {
        let Ok(origin) = origin_of_page(page_url) else {
            return Vec::new();
        };
        let mut items: Vec<TotpSummary> = self
            .file
            .entries
            .iter()
            .filter(|entry| entry.origin == origin)
            .map(Self::summary)
            .collect();
        items.sort_by(|a, b| {
            b.updated_at
                .cmp(&a.updated_at)
                .then_with(|| a.item_id.cmp(&b.item_id))
        });
        items
    }

    /// Generates a TOTP code at `unix_secs` only when `page_url` matches the exact stored origin.
    pub fn generate_code(
        &self,
        item_id: &str,
        page_url: &str,
        unix_secs: u64,
    ) -> Result<Zeroizing<String>, TotpError> {
        let origin = origin_of_page(page_url)
            .map_err(|error| TotpError::Vault(VaultError::InvalidArgument(error.to_string())))?;
        let entry = self
            .file
            .entries
            .iter()
            .find(|entry| entry.item_id == item_id && entry.origin == origin)
            .ok_or(TotpError::NotFound)?;
        let (secret, algo, digits, period) = open_totp_entry(entry, &self.key)?;
        generate_totp(&secret, unix_secs, period, digits, algo)
    }

    /// Generates the current wall-clock TOTP code for `(item_id, page_url)`.
    pub fn generate_current_code(
        &self,
        item_id: &str,
        page_url: &str,
    ) -> Result<Zeroizing<String>, TotpError> {
        self.generate_code(item_id, page_url, current_unix_secs())
    }

    /// Deletes the TOTP entry for `(item_id, exact origin)`.
    pub fn delete(&mut self, item_id: &str, origin: &str) -> Result<(), VaultError> {
        let origin = canonicalize_origin(origin)
            .map_err(|error| VaultError::InvalidArgument(error.to_string()))?;
        let _lock = StoreFileLock::acquire(&self.path)?;
        self.reload_locked()?;
        let index = self
            .file
            .entries
            .iter()
            .position(|entry| entry.item_id == item_id && entry.origin == origin)
            .ok_or_else(|| VaultError::NotFound(item_id.to_string()))?;
        let removed = self.file.entries.remove(index);
        if let Err(error) = self.persist_locked() {
            self.file.entries.insert(index, removed);
            return Err(error);
        }
        Ok(())
    }

    /// Deletes all TOTP entries linked to `item_id` (e.g. when the parent login is deleted).
    pub fn delete_for_item(&mut self, item_id: &str) -> Result<bool, VaultError> {
        let _lock = StoreFileLock::acquire(&self.path)?;
        self.reload_locked()?;
        let before = self.file.entries.clone();
        self.file.entries.retain(|entry| entry.item_id != item_id);
        if self.file.entries.len() == before.len() {
            return Ok(false);
        }
        if let Err(error) = self.persist_locked() {
            self.file.entries = before;
            return Err(error);
        }
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::browser::vault::keystore::MemoryKeyStore;

    #[test]
    fn base32_decodes_rfc4648_and_rejects_malformed_inputs() {
        assert_eq!(
            decode_base32("GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ")
                .unwrap()
                .as_slice(),
            b"12345678901234567890"
        );
        // Case-insensitive with whitespace and dashes and padding.
        assert_eq!(
            decode_base32("jbsw-y3dp fqqh o33s nrsc c===").unwrap().as_slice(),
            b"Hello, world!"
        );
        assert!(matches!(decode_base32(""), Err(TotpError::EmptySecret)));
        assert!(matches!(decode_base32("   "), Err(TotpError::EmptySecret)));
        assert!(matches!(
            decode_base32("INVALID!0189"),
            Err(TotpError::InvalidBase32)
        ));
        // Padding in the middle must fail.
        assert!(matches!(
            decode_base32("JBSW=Y3DP"),
            Err(TotpError::InvalidBase32)
        ));
        // Invalid unpadded length mod 8 (1, 3, 6).
        assert!(matches!(decode_base32("A"), Err(TotpError::InvalidBase32)));
        assert!(matches!(decode_base32("AAA"), Err(TotpError::InvalidBase32)));
    }

    #[test]
    fn hotp_matches_rfc4226_test_vectors() {
        let secret = b"12345678901234567890";
        let expected = [
            "755224", "287082", "359152", "969429", "338314", "254676", "287922", "162583",
            "399871", "520489",
        ];
        for (counter, want) in expected.iter().enumerate() {
            let got = generate_hotp(secret, counter as u64, 6, TotpAlgorithm::Sha1).unwrap();
            assert_eq!(got.as_str(), *want, "counter={counter}");
        }
    }

    #[test]
    fn totp_matches_rfc6238_official_test_vectors() {
        let seed_sha1 = b"12345678901234567890";
        let seed_sha256 = b"12345678901234567890123456789012";
        let seed_sha512 =
            b"1234567890123456789012345678901234567890123456789012345678901234";

        let vectors = [
            (59u64, "94287082", "46119246", "90693936"),
            (1_111_111_109, "07081804", "68084774", "25091201"),
            (1_111_111_111, "14050471", "67062674", "99943326"),
            (1_234_567_890, "89005924", "91819424", "93441116"),
            (2_000_000_000, "69279037", "90698825", "38618901"),
            (20_000_000_000, "65353130", "77737706", "47863826"),
        ];

        for (t, want_sha1, want_sha256, want_sha512) in vectors {
            assert_eq!(
                generate_totp(seed_sha1, t, 30, 8, TotpAlgorithm::Sha1)
                    .unwrap()
                    .as_str(),
                want_sha1,
                "SHA1 at T={t}"
            );
            assert_eq!(
                generate_totp(seed_sha256, t, 30, 8, TotpAlgorithm::Sha256)
                    .unwrap()
                    .as_str(),
                want_sha256,
                "SHA256 at T={t}"
            );
            assert_eq!(
                generate_totp(seed_sha512, t, 30, 8, TotpAlgorithm::Sha512)
                    .unwrap()
                    .as_str(),
                want_sha512,
                "SHA512 at T={t}"
            );
        }
        assert_eq!(totp_remaining_secs(59, 30), 1);
        assert_eq!(totp_remaining_secs(60, 30), 30);
    }

    #[test]
    fn otpauth_uri_parses_defaults_params_and_redacts_debug() {
        let uri = "otpauth://totp/GitHub:alice%40example.com?secret=GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ&issuer=GitHub&algorithm=SHA256&digits=8&period=30";
        let parsed = parse_otpauth_uri(uri).unwrap();
        assert_eq!(parsed.issuer.as_deref(), Some("GitHub"));
        assert_eq!(parsed.account.as_deref(), Some("alice@example.com"));
        assert_eq!(parsed.algorithm, TotpAlgorithm::Sha256);
        assert_eq!(parsed.digits, 8);
        assert_eq!(parsed.period, 30);
        assert_eq!(parsed.secret.as_slice(), b"12345678901234567890");

        let debug = format!("{parsed:?}");
        assert!(debug.contains("[REDACTED]"));
        assert!(!debug.contains("1234567890"));
        assert!(!debug.contains("GEZDGNBV"));

        // Reject HOTP and invalid schemes/digits/periods.
        assert!(parse_otpauth_uri("otpauth://hotp/Test?secret=GEZDGNBV").is_err());
        assert!(parse_otpauth_uri("https://example.com/?secret=GEZDGNBV").is_err());
        assert!(parse_otpauth_uri("otpauth://totp/Test?secret=GEZDGNBV&digits=4").is_err());
        assert!(parse_otpauth_uri("otpauth://totp/Test?secret=GEZDGNBV&period=0").is_err());
    }

    #[test]
    fn totp_store_encrypts_seeds_enforces_exact_origin_and_tamper_resistance() {
        let dir = tempfile::tempdir().unwrap();
        let keystore = MemoryKeyStore::default();
        let mut store = TotpStore::open_in_data_dir(dir.path(), &keystore).unwrap();

        let uri = "otpauth://totp/Example:ada?secret=GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ&digits=8";
        let summary = store
            .set_from_uri("login-1", "https://example.com", uri)
            .unwrap();
        assert_eq!(summary.item_id, "login-1");
        assert_eq!(summary.origin, "https://example.com");
        assert_eq!(summary.digits, 8);

        // Disk file exists at <data>/browser/vault-totp.json, is 0600 on Unix, and never leaks plaintext secret.
        let disk_path = TotpStore::default_path(dir.path());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&disk_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "TOTP store file must be owner-only 0600");
        }
        let raw = std::fs::read_to_string(&disk_path).unwrap();
        assert!(!raw.contains("GEZDGNBV"));
        assert!(!raw.contains("12345678901234567890"));
        assert!(raw.contains("\"totp_seed\""));

        // Second handle updating another entry under lock preserves the first entry on disk.
        let mut handle_b = TotpStore::open_in_data_dir(dir.path(), &keystore).unwrap();
        handle_b
            .set_from_uri("login-2", "https://other.example", uri)
            .unwrap();
        assert_eq!(
            TotpStore::open_in_data_dir(dir.path(), &keystore)
                .unwrap()
                .list()
                .len(),
            2
        );

        // Re-open from disk and verify RFC 6238 code generation on exact origin only.
        let reopened = TotpStore::open_in_data_dir(dir.path(), &keystore).unwrap();
        let code = reopened
            .generate_code("login-1", "https://example.com/2fa?step=2", 59)
            .unwrap();
        assert_eq!(code.as_str(), "94287082");

        // Subdomain, scheme downgrade, and port mismatch must all fail.
        for bad_url in [
            "http://example.com/2fa",
            "https://sub.example.com/2fa",
            "https://example.com:8443/2fa",
            "https://evil.test/2fa",
        ] {
            assert!(matches!(
                reopened.generate_code("login-1", bad_url, 59),
                Err(TotpError::NotFound)
            ));
        }

        // Tampering with stored origin (AAD binding) must fail decryption on reopen.
        let mut tampered: serde_json::Value = serde_json::from_str(&raw).unwrap();
        tampered["entries"][0]["origin"] = serde_json::json!("https://evil.test");
        std::fs::write(&disk_path, serde_json::to_vec_pretty(&tampered).unwrap()).unwrap();
        assert!(matches!(
            TotpStore::open_in_data_dir(dir.path(), &keystore),
            Err(VaultError::Corrupted(_))
        ));
    }
}
