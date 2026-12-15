// Copyright 2026 Maho Browser. All rights reserved.

//! Injected-key handling and per-account credential decryption.
//!
//! The mail helper injects two keys via `MahoMailInjectKeys`:
//!   * `sqlcipher_key`  — carried for the transfer artifact format only; the
//!     mail database itself is a plain SQLite file and is never keyed.
//!   * `credential_key` — a 32-byte AES-256-GCM key used to decrypt per-account
//!     credentials stored in the `encrypted_credentials` table.
//!
//! This mirrors the AES-256-GCM scheme in `ferryx_mail_core::credential_store`, except
//! the key is supplied by the browser (HC1) instead of the OS keyring.

use aes_gcm::aead::{Aead, KeyInit, Payload};
use aes_gcm::{Aes256Gcm, Nonce};
use base64::Engine as _;
use rand::RngCore;
use rusqlite::Connection;

use crate::error::{MailFfiError, Result};

/// Decode the injected credential key string into a 32-byte AES key.
///
/// Accepts standard base64 that decodes to exactly 32 bytes (maho-core format),
/// or a 64-char hex string. Any other input is rejected with an error: silently
/// downgrading to a low-entropy key (e.g. an all-zero key for empty input) would
/// encrypt every account credential under an attacker-guessable key, which is
/// strictly worse than failing closed and disabling mail.
pub fn decode_credential_key(raw: &str) -> Result<[u8; 32]> {
    let trimmed = raw.trim();

    if let Ok(bytes) = base64::prelude::BASE64_STANDARD.decode(trimmed) {
        if bytes.len() == 32 {
            let mut key = [0u8; 32];
            key.copy_from_slice(&bytes);
            return Ok(key);
        }
    }

    if trimmed.len() == 64 {
        if let Some(bytes) = decode_hex(trimmed) {
            if bytes.len() == 32 {
                let mut key = [0u8; 32];
                key.copy_from_slice(&bytes);
                return Ok(key);
            }
        }
    }

    // Fail closed: an unrecognized key must never be silently folded into a
    // low-entropy AES key.
    Err(MailFfiError::InvalidKey(
        "credential_key must be base64 or hex encoding exactly 32 bytes",
    ))
}

fn decode_hex(s: &str) -> Option<Vec<u8>> {
    if !s.len().is_multiple_of(2) {
        return None;
    }
    let mut out = Vec::with_capacity(s.len() / 2);
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let hi = (bytes[i] as char).to_digit(16)?;
        let lo = (bytes[i + 1] as char).to_digit(16)?;
        out.push(((hi << 4) | lo) as u8);
        i += 2;
    }
    Some(out)
}

pub(crate) fn decrypt(key: &[u8; 32], ciphertext: &[u8], nonce_bytes: &[u8]) -> Result<String> {
    if nonce_bytes.len() != 12 {
        return Err(MailFfiError::CredentialDecrypt(
            "invalid nonce length".into(),
        ));
    }
    let cipher = Aes256Gcm::new_from_slice(key)
        .map_err(|e| MailFfiError::CredentialDecrypt(format!("cipher init: {e}")))?;
    let nonce = Nonce::from_slice(nonce_bytes);
    let plaintext = cipher
        .decrypt(nonce, ciphertext)
        .map_err(|e| MailFfiError::CredentialDecrypt(format!("decrypt: {e}")))?;
    String::from_utf8(plaintext).map_err(|e| MailFfiError::CredentialDecrypt(format!("utf8: {e}")))
}

/// The associated data binding a stored credential to its `(account_id, credential_type)`
/// row, so a ciphertext copied into another account's or another type's row fails to
/// decrypt. Shared with the transfer export in `ferryx_mail_core`.
pub(crate) fn credential_aad(account_id: &str, credential_type: &str) -> Vec<u8> {
    ferryx_mail_core::transfer::credential_aad(account_id, credential_type)
}

/// Decrypts a row bound to `aad`.
fn decrypt_bound(
    key: &[u8; 32],
    aad: &[u8],
    ciphertext: &[u8],
    nonce_bytes: &[u8],
) -> Result<String> {
    if nonce_bytes.len() != 12 {
        return Err(MailFfiError::CredentialDecrypt(
            "invalid nonce length".into(),
        ));
    }
    let cipher = Aes256Gcm::new_from_slice(key)
        .map_err(|e| MailFfiError::CredentialDecrypt(format!("cipher init: {e}")))?;
    let plaintext = cipher
        .decrypt(
            Nonce::from_slice(nonce_bytes),
            Payload {
                msg: ciphertext,
                aad,
            },
        )
        .map_err(|e| MailFfiError::CredentialDecrypt(format!("decrypt: {e}")))?;
    String::from_utf8(plaintext).map_err(|e| MailFfiError::CredentialDecrypt(format!("utf8: {e}")))
}

/// How a stored row decrypted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CredentialFormat {
    /// Bound to its account and type.
    Bound,
    /// Written before the binding existed (no associated data); re-encrypt it.
    Legacy,
}

/// Decrypts a stored row: bound rows first, then the legacy no-AAD layout. A bound row can
/// never pass the legacy path, so the fallback does not let a new row move between accounts.
pub(crate) fn decrypt_stored(
    key: &[u8; 32],
    account_id: &str,
    credential_type: &str,
    ciphertext: &[u8],
    nonce_bytes: &[u8],
) -> Result<(String, CredentialFormat)> {
    let aad = credential_aad(account_id, credential_type);
    match decrypt_bound(key, &aad, ciphertext, nonce_bytes) {
        Ok(value) => Ok((value, CredentialFormat::Bound)),
        Err(bound_error) => match decrypt(key, ciphertext, nonce_bytes) {
            Ok(value) => Ok((value, CredentialFormat::Legacy)),
            Err(_) => Err(bound_error),
        },
    }
}

/// Encrypt `plaintext` under `key` with AES-256-GCM, bound to `aad`, mirroring the layout read
/// by [`get_encrypted_credential`]: a fresh 12-byte nonce plus the AEAD
/// ciphertext (with the appended GCM tag). Returns `(ciphertext, nonce)`.
fn encrypt(key: &[u8; 32], plaintext: &str, aad: &[u8]) -> Result<(Vec<u8>, Vec<u8>)> {
    let mut nonce_bytes = [0u8; 12];
    rand::thread_rng().fill_bytes(&mut nonce_bytes);
    let cipher = Aes256Gcm::new_from_slice(key)
        .map_err(|e| MailFfiError::CredentialEncrypt(format!("cipher init: {e}")))?;
    let nonce = Nonce::from_slice(&nonce_bytes);
    let ciphertext = cipher
        .encrypt(
            nonce,
            Payload {
                msg: plaintext.as_bytes(),
                aad,
            },
        )
        .map_err(|e| MailFfiError::CredentialEncrypt(format!("encrypt: {e}")))?;
    Ok((ciphertext, nonce_bytes.to_vec()))
}

/// Encrypt and persist a per-account credential into `encrypted_credentials`,
/// matching the AES-256-GCM nonce/ciphertext layout consumed by
/// [`get_encrypted_credential`]. Re-storing the same
/// `(account_id, credential_type)` overwrites the prior value with a fresh
/// nonce.
///
/// `credential_type` is one of `"password"`, `"oauth2_access_token"`,
/// `"oauth2_refresh_token"`, `"oauth2_client_secret"`.
pub fn store_encrypted_credential(
    conn: &Connection,
    credential_key: &[u8; 32],
    account_id: &str,
    credential_type: &str,
    plaintext: &str,
) -> Result<()> {
    let aad = credential_aad(account_id, credential_type);
    let (ciphertext, nonce) = encrypt(credential_key, plaintext, &aad)?;
    conn.execute(
        "INSERT INTO encrypted_credentials
             (account_id, credential_type, encrypted_value, nonce, updated_at)
         VALUES (?1, ?2, ?3, ?4, datetime('now'))
         ON CONFLICT(account_id, credential_type) DO UPDATE SET
             encrypted_value = excluded.encrypted_value,
             nonce = excluded.nonce,
             updated_at = excluded.updated_at",
        rusqlite::params![account_id, credential_type, ciphertext, nonce],
    )?;
    Ok(())
}

/// Look up and decrypt a stored credential for an account, if present in the
/// `encrypted_credentials` table.
///
/// `credential_type` is one of `"password"`, `"oauth2_access_token"`,
/// `"oauth2_refresh_token"`, `"oauth2_client_secret"`.
pub fn get_encrypted_credential(
    conn: &Connection,
    credential_key: &[u8; 32],
    account_id: &str,
    credential_type: &str,
) -> Result<Option<String>> {
    let row: std::result::Result<(Vec<u8>, Vec<u8>), rusqlite::Error> = conn.query_row(
        "SELECT encrypted_value, nonce FROM encrypted_credentials
         WHERE account_id = ?1 AND credential_type = ?2",
        rusqlite::params![account_id, credential_type],
        |row| Ok((row.get(0)?, row.get(1)?)),
    );

    match row {
        Ok((ciphertext, nonce)) => {
            let (value, format) = decrypt_stored(
                credential_key,
                account_id,
                credential_type,
                &ciphertext,
                &nonce,
            )?;
            if format == CredentialFormat::Legacy {
                // Upgrade in place so the row is bound from now on. Best effort: a read must
                // not fail because the write did (e.g. a read-only moment).
                if let Err(e) = store_encrypted_credential(
                    conn,
                    credential_key,
                    account_id,
                    credential_type,
                    &value,
                ) {
                    log::warn!(
                        "[mail-ffi] could not re-encrypt legacy {credential_type} for {account_id}: {e}"
                    );
                }
            }
            Ok(Some(value))
        }
        Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
        Err(e) => Err(MailFfiError::Core(
            ferryx_mail_core::error::AppError::Database(e),
        )),
    }
}

/// Re-encrypts every legacy (unbound) credential row with its account/type binding. Returns
/// how many rows were upgraded. Rows that decrypt under neither layout are left untouched.
/// Safe to call on every store open; bound rows are skipped.
pub fn upgrade_legacy_credentials(conn: &Connection, credential_key: &[u8; 32]) -> Result<usize> {
    let rows = {
        let mut statement = conn.prepare(
            "SELECT account_id, credential_type, encrypted_value, nonce FROM encrypted_credentials",
        )?;
        let rows = statement
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Vec<u8>>(2)?,
                    row.get::<_, Vec<u8>>(3)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows
    };
    let mut upgraded = 0;
    for (account_id, credential_type, ciphertext, nonce) in rows {
        if let Ok((value, CredentialFormat::Legacy)) = decrypt_stored(
            credential_key,
            &account_id,
            &credential_type,
            &ciphertext,
            &nonce,
        ) {
            store_encrypted_credential(
                conn,
                credential_key,
                &account_id,
                &credential_type,
                &value,
            )?;
            upgraded += 1;
        }
    }
    Ok(upgraded)
}

#[cfg(test)]
#[allow(clippy::disallowed_methods)]
mod tests {
    use super::*;

    fn encrypt(key: &[u8; 32], plaintext: &str) -> (Vec<u8>, Vec<u8>) {
        // Deterministic nonce is fine for a unit test (never reused in prod).
        let nonce_bytes = [9u8; 12];
        let cipher = Aes256Gcm::new_from_slice(key).unwrap();
        let nonce = Nonce::from_slice(&nonce_bytes);
        let ct = cipher.encrypt(nonce, plaintext.as_bytes()).unwrap();
        (ct, nonce_bytes.to_vec())
    }

    #[test]
    fn base64_key_roundtrips() {
        let raw_bytes = [7u8; 32];
        let b64 = base64::prelude::BASE64_STANDARD.encode(raw_bytes);
        assert_eq!(decode_credential_key(&b64).unwrap(), raw_bytes);
    }

    #[test]
    fn hex_key_roundtrips() {
        let raw_bytes = [0xABu8; 32];
        let hex: String = raw_bytes.iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(decode_credential_key(&hex).unwrap(), raw_bytes);
    }

    #[test]
    fn rejects_invalid_key_instead_of_downgrading() {
        // Empty / short / non-encoded keys MUST be rejected, never silently
        // folded into a low-entropy AES key (crypto-downgrade).
        assert!(decode_credential_key("").is_err());
        assert!(decode_credential_key("short").is_err());
        assert!(decode_credential_key("not-a-valid-key").is_err());
    }

    #[test]
    fn encrypt_then_get_credential() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE encrypted_credentials (
                account_id TEXT NOT NULL,
                credential_type TEXT NOT NULL,
                encrypted_value BLOB NOT NULL,
                nonce BLOB NOT NULL,
                PRIMARY KEY (account_id, credential_type)
            );",
        )
        .unwrap();

        let key = [42u8; 32];
        let (ct, nonce) = encrypt(&key, "hunter2");
        conn.execute(
            "INSERT INTO encrypted_credentials (account_id, credential_type, encrypted_value, nonce)
             VALUES (?1, ?2, ?3, ?4)",
            rusqlite::params!["acc1", "password", ct, nonce],
        )
        .unwrap();

        let got = get_encrypted_credential(&conn, &key, "acc1", "password").unwrap();
        assert_eq!(got.as_deref(), Some("hunter2"));

        let missing = get_encrypted_credential(&conn, &key, "acc1", "oauth2_access_token").unwrap();
        assert!(missing.is_none());
    }

    #[test]
    fn wrong_key_fails_decrypt() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE encrypted_credentials (
                account_id TEXT NOT NULL,
                credential_type TEXT NOT NULL,
                encrypted_value BLOB NOT NULL,
                nonce BLOB NOT NULL,
                PRIMARY KEY (account_id, credential_type)
            );",
        )
        .unwrap();
        let key = [1u8; 32];
        let (ct, nonce) = encrypt(&key, "secret");
        conn.execute(
            "INSERT INTO encrypted_credentials (account_id, credential_type, encrypted_value, nonce)
             VALUES (?1, ?2, ?3, ?4)",
            rusqlite::params!["acc1", "password", ct, nonce],
        )
        .unwrap();

        let wrong = [2u8; 32];
        assert!(get_encrypted_credential(&conn, &wrong, "acc1", "password").is_err());
    }

    #[test]
    fn test_nonce_entropy_not_fixed_uuid_version() {
        let key = [0u8; 32];
        let mut all_have_uuid_v4_nibble = true;
        for _ in 0..50 {
            let (_, nonce) = super::encrypt(&key, "test", b"").unwrap();
            // UUIDv4 has version 4 in byte 6: high nibble == 4
            if (nonce[6] >> 4) != 0x4 {
                all_have_uuid_v4_nibble = false;
                break;
            }
        }
        assert!(
            !all_have_uuid_v4_nibble,
            "nonce should not be derived from UUIDv4 (fixed version bit 0x4 in byte 6)"
        );
    }

    fn creds_table(conn: &Connection) {
        conn.execute_batch(
            "CREATE TABLE encrypted_credentials (
                account_id TEXT NOT NULL,
                credential_type TEXT NOT NULL,
                encrypted_value BLOB NOT NULL,
                nonce BLOB NOT NULL,
                created_at TEXT NOT NULL DEFAULT (datetime('now')),
                updated_at TEXT NOT NULL DEFAULT (datetime('now')),
                PRIMARY KEY (account_id, credential_type)
            );",
        )
        .unwrap();
    }

    #[test]
    fn store_encrypted_credential_roundtrips_through_get() {
        let conn = Connection::open_in_memory().unwrap();
        creds_table(&conn);
        let key = [55u8; 32];

        store_encrypted_credential(&conn, &key, "acc1", "password", "hunter2").unwrap();

        let got = get_encrypted_credential(&conn, &key, "acc1", "password").unwrap();
        assert_eq!(got.as_deref(), Some("hunter2"));
    }

    #[test]
    fn store_encrypted_credential_reencrypts_on_overwrite() {
        let conn = Connection::open_in_memory().unwrap();
        creds_table(&conn);
        let key = [77u8; 32];

        store_encrypted_credential(&conn, &key, "acc1", "password", "old").unwrap();
        store_encrypted_credential(&conn, &key, "acc1", "password", "new").unwrap();

        let got = get_encrypted_credential(&conn, &key, "acc1", "password").unwrap();
        assert_eq!(got.as_deref(), Some("new"));

        // Exactly one row survives the overwrite (upsert, not duplicate insert).
        let count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM encrypted_credentials WHERE account_id = 'acc1'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(count, 1);
    }

    #[test]
    fn store_encrypted_credential_wrong_key_fails_decrypt() {
        let conn = Connection::open_in_memory().unwrap();
        creds_table(&conn);
        let key = [3u8; 32];

        store_encrypted_credential(&conn, &key, "acc1", "password", "secret").unwrap();

        let wrong = [4u8; 32];
        assert!(get_encrypted_credential(&conn, &wrong, "acc1", "password").is_err());
    }

    #[test]
    fn a_credential_does_not_decrypt_in_another_accounts_row() {
        let conn = Connection::open_in_memory().unwrap();
        creds_table(&conn);
        let key = [21u8; 32];
        store_encrypted_credential(&conn, &key, "victim", "password", "victim-secret").unwrap();
        store_encrypted_credential(&conn, &key, "attacker", "password", "attacker-secret").unwrap();
        // Copy the victim's ciphertext into the attacker's row.
        conn.execute(
            "UPDATE encrypted_credentials SET
                encrypted_value = (SELECT encrypted_value FROM encrypted_credentials WHERE account_id='victim'),
                nonce = (SELECT nonce FROM encrypted_credentials WHERE account_id='victim')
             WHERE account_id='attacker'",
            [],
        )
        .unwrap();
        assert!(get_encrypted_credential(&conn, &key, "attacker", "password").is_err());
        // Nor across credential types of one account.
        store_encrypted_credential(&conn, &key, "victim", "oauth2_client_secret", "s").unwrap();
        conn.execute(
            "UPDATE encrypted_credentials SET
                encrypted_value = (SELECT encrypted_value FROM encrypted_credentials WHERE account_id='victim' AND credential_type='password'),
                nonce = (SELECT nonce FROM encrypted_credentials WHERE account_id='victim' AND credential_type='password')
             WHERE account_id='victim' AND credential_type='oauth2_client_secret'",
            [],
        )
        .unwrap();
        assert!(get_encrypted_credential(&conn, &key, "victim", "oauth2_client_secret").is_err());
        assert_eq!(
            get_encrypted_credential(&conn, &key, "victim", "password")
                .unwrap()
                .as_deref(),
            Some("victim-secret")
        );
    }

    #[test]
    fn a_legacy_row_still_reads_and_is_rebound_on_read() {
        let conn = Connection::open_in_memory().unwrap();
        creds_table(&conn);
        let key = [31u8; 32];
        let (ct, nonce) = encrypt(&key, "legacy-secret");
        conn.execute(
            "INSERT INTO encrypted_credentials (account_id, credential_type, encrypted_value, nonce)
             VALUES ('acc1', 'password', ?1, ?2)",
            rusqlite::params![ct, nonce],
        )
        .unwrap();
        assert_eq!(
            get_encrypted_credential(&conn, &key, "acc1", "password")
                .unwrap()
                .as_deref(),
            Some("legacy-secret")
        );
        let (stored, stored_nonce): (Vec<u8>, Vec<u8>) = conn
            .query_row(
                "SELECT encrypted_value, nonce FROM encrypted_credentials WHERE account_id='acc1'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_ne!(stored, ct, "the legacy row must be re-encrypted");
        assert_eq!(
            decrypt_stored(&key, "acc1", "password", &stored, &stored_nonce).unwrap(),
            ("legacy-secret".to_string(), CredentialFormat::Bound)
        );
        // The rebound row no longer decrypts without its binding.
        assert!(decrypt(&key, &stored, &stored_nonce).is_err());
    }

    #[test]
    fn upgrade_rebinds_only_legacy_rows() {
        let conn = Connection::open_in_memory().unwrap();
        creds_table(&conn);
        let key = [41u8; 32];
        let (ct, nonce) = encrypt(&key, "old");
        conn.execute(
            "INSERT INTO encrypted_credentials (account_id, credential_type, encrypted_value, nonce)
             VALUES ('acc1', 'password', ?1, ?2)",
            rusqlite::params![ct, nonce],
        )
        .unwrap();
        store_encrypted_credential(&conn, &key, "acc2", "password", "new").unwrap();
        assert_eq!(upgrade_legacy_credentials(&conn, &key).unwrap(), 1);
        assert_eq!(upgrade_legacy_credentials(&conn, &key).unwrap(), 0);
        assert_eq!(
            get_encrypted_credential(&conn, &key, "acc1", "password")
                .unwrap()
                .as_deref(),
            Some("old")
        );
    }
}
