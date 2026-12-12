//! One-time import of a Maho Mail store (`app.mahomail.mail/maho_mail.db`) into the Ferryx store.
//!
//! Maho kept the database under SQLCipher and every account secret under its own credential
//! key. The caller decrypts the database to a plain SQLite copy first (`sqlcipher_export`); this
//! module then takes that copy as the new store: it migrates the schema forward (v48 -> current;
//! v51 resets each folder's sync cursor, so the next sync re-reads every folder from its server),
//! re-encrypts each stored secret from Maho's credential key to the Ferryx one, rewrites
//! RFC 2822 dates as RFC 3339 so date ordering and `julianday()` see every message, and drops
//! the AI configuration and agent history that pointed at Maho's local model server.
//!
//! The target must not exist yet: an import never merges into or replaces a live store.

use std::path::Path;

use rusqlite::Connection;

use crate::error::{MailFfiError, Result};

/// What an import moved.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct ImportReport {
    pub accounts: i64,
    pub folders: i64,
    pub emails: i64,
    pub credentials: i64,
    pub dates_normalized: i64,
}

/// Imports the decrypted Maho store at `plain_copy` as the Ferryx store at `target`.
///
/// `legacy_key` decrypts Maho's `encrypted_credentials`; `credential_key` is the Ferryx store
/// key the rows are re-encrypted with. The copy is moved, not read in place, so the decrypted
/// file never outlives the import.
pub fn import_legacy_store(
    plain_copy: &Path,
    target: &Path,
    legacy_key: &[u8; 32],
    credential_key: &[u8; 32],
) -> Result<ImportReport> {
    if target.exists() {
        return Err(MailFfiError::Internal(format!(
            "{} already exists; the import only creates a new mail store",
            target.display()
        )));
    }
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent).map_err(|e| MailFfiError::Internal(e.to_string()))?;
    }
    let staging = target.with_extension("importing");
    std::fs::copy(plain_copy, &staging).map_err(|e| MailFfiError::Internal(e.to_string()))?;
    let report = (|| {
        let conn = ferryx_mail_core::db::init_database(&staging)?;
        let report = rewrite(&conn, legacy_key, credential_key)?;
        conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")?;
        drop(conn);
        Ok::<_, MailFfiError>(report)
    })();
    let report = match report {
        Ok(report) => report,
        Err(error) => {
            remove_store_files(&staging);
            return Err(error);
        }
    };
    std::fs::rename(&staging, target).map_err(|e| MailFfiError::Internal(e.to_string()))?;
    remove_store_files(&staging);
    Ok(report)
}

fn remove_store_files(path: &Path) {
    for suffix in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
    }
}

fn count(conn: &Connection, table: &str) -> Result<i64> {
    Ok(
        conn.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
            row.get(0)
        })?,
    )
}

fn rewrite(
    conn: &Connection,
    legacy_key: &[u8; 32],
    credential_key: &[u8; 32],
) -> Result<ImportReport> {
    let tx = conn.unchecked_transaction()?;

    let secrets: Vec<(String, String, Vec<u8>, Vec<u8>)> = {
        let mut stmt = tx.prepare(
            "SELECT account_id, credential_type, encrypted_value, nonce FROM encrypted_credentials
             WHERE account_id IN (SELECT id FROM accounts)",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })?;
        rows.collect::<std::result::Result<_, _>>()?
    };
    // Secrets of no account (Maho's AI provider keys) do not come over.
    tx.execute("DELETE FROM encrypted_credentials", [])?;
    for (account_id, credential_type, ciphertext, nonce) in &secrets {
        // Maho rows carry no associated data; a row bound to its account (B14) reads too.
        let (plaintext, _) = crate::credentials::decrypt_stored(
            legacy_key,
            account_id,
            credential_type,
            ciphertext,
            nonce,
        )?;
        crate::credentials::store_encrypted_credential(
            &tx,
            credential_key,
            account_id,
            credential_type,
            &plaintext,
        )?;
    }

    let dated: Vec<(String, String)> = {
        let mut stmt = tx.prepare(
            "SELECT id, date FROM emails WHERE date IS NOT NULL AND date NOT LIKE '____-__-__%'",
        )?;
        let rows = stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
        rows.collect::<std::result::Result<_, _>>()?
    };
    let mut dates_normalized = 0;
    for (id, raw) in &dated {
        if let Some(parsed) = parse_header_date(raw) {
            tx.execute(
                "UPDATE emails SET date = ?1 WHERE id = ?2",
                rusqlite::params![parsed.to_rfc3339(), id],
            )?;
            dates_normalized += 1;
        }
    }

    for table in [
        "ai_configs",
        "ai_action_log",
        "agent_messages",
        "agent_sessions",
        "agent_chat_messages",
        "agent_chat_sessions",
    ] {
        let exists: bool = tx
            .prepare("SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1")?
            .exists([table])?;
        if exists {
            tx.execute(&format!("DELETE FROM {table}"), [])?;
        }
    }
    tx.commit()?;

    Ok(ImportReport {
        accounts: count(conn, "accounts")?,
        folders: count(conn, "folders")?,
        emails: count(conn, "emails")?,
        credentials: secrets.len() as i64,
        dates_normalized,
    })
}

/// An RFC 2822 `Date:` header as mail servers send it. Beyond chrono's strict parser it accepts a
/// zone comment glued to the offset (`+0900(KST)`), a bare zone abbreviation in place of the
/// offset (`KST`, `JST`), and a one-digit time field (`23:3:20`), all seen in real mailboxes.
fn parse_header_date(raw: &str) -> Option<chrono::DateTime<chrono::FixedOffset>> {
    let mut text = match raw.find('(') {
        Some(index) => raw[..index].trim().to_string(),
        None => raw.trim().to_string(),
    };
    for (zone, offset) in [
        ("KST", "+0900"),
        ("JST", "+0900"),
        ("CST", "-0600"),
        ("PST", "-0800"),
        ("PDT", "-0700"),
        ("EST", "-0500"),
        ("EDT", "-0400"),
    ] {
        if let Some(stripped) = text.strip_suffix(zone) {
            text = format!("{}{offset}", stripped);
            break;
        }
    }
    let words: Vec<String> = text
        .split_whitespace()
        .map(|word| {
            if word.contains(':')
                && word
                    .split(':')
                    .all(|part| !part.is_empty() && part.chars().all(|c| c.is_ascii_digit()))
            {
                word.split(':')
                    .map(|part| format!("{part:0>2}"))
                    .collect::<Vec<_>>()
                    .join(":")
            } else {
                word.to_string()
            }
        })
        .collect();
    chrono::DateTime::parse_from_rfc2822(&words.join(" ")).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn legacy_store(path: &Path, legacy_key: &[u8; 32]) {
        let conn = ferryx_mail_core::db::init_database(path).unwrap();
        conn.execute(
            "INSERT INTO accounts (id, email, display_name, imap_host, imap_port, imap_encryption, smtp_host, smtp_port, smtp_encryption, username, auth_type)
             VALUES ('acc1', 'a@example.com', 'A', 'imap.example.com', 993, 'Tls', 'smtp.example.com', 465, 'Tls', 'a@example.com', 'password')",
            [],
        )
        .unwrap();
        conn.execute("INSERT INTO folders (id, account_id, name, path, folder_type, last_synced_uid) VALUES ('f1', 'acc1', 'INBOX', 'INBOX', 'inbox', 77)", []).unwrap();
        conn.execute(
            "INSERT INTO emails (id, account_id, folder_id, uid, message_id, subject, from_address, to_addresses, date, is_read, is_starred, is_draft, has_attachments, raw_size)
             VALUES ('e1', 'acc1', 'f1', 1, '<m1@x>', 'Old', 'b@example.com', '[]', 'Wed, 25 Jan 2023 17:56:38 -0800', 0, 0, 0, 0, 1),
                    ('e2', 'acc1', 'f1', 2, '<m2@x>', 'New', 'b@example.com', '[]', '2026-03-20T13:13:23+09:00', 0, 0, 0, 0, 1)",
            [],
        )
        .unwrap();
        crate::credentials::store_encrypted_credential(
            &conn,
            legacy_key,
            "acc1",
            "password",
            "imap-secret",
        )
        .unwrap();
        crate::credentials::store_encrypted_credential(
            &conn,
            legacy_key,
            "ai",
            "maho-mail-ai-openai",
            "sk-old",
        )
        .unwrap();
        conn.execute("INSERT INTO ai_configs (id, provider, model, feature) VALUES ('c1', 'ollama', 'm', 'default')", []).unwrap();
    }

    #[test]
    fn imports_accounts_and_mail_and_rekeys_their_secrets() {
        let dir = std::env::temp_dir().join(format!("legacy-import-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let legacy = dir.join("plain.db");
        let target = dir.join("mail").join("mail.db");
        let (old_key, new_key) = ([1u8; 32], [2u8; 32]);
        legacy_store(&legacy, &old_key);

        let report = import_legacy_store(&legacy, &target, &old_key, &new_key).unwrap();

        assert_eq!(
            report,
            ImportReport {
                accounts: 1,
                folders: 1,
                emails: 2,
                credentials: 1,
                dates_normalized: 1
            }
        );
        let conn = ferryx_mail_core::db::init_database(&target).unwrap();
        let secret =
            crate::credentials::get_encrypted_credential(&conn, &new_key, "acc1", "password")
                .unwrap();
        assert_eq!(secret.as_deref(), Some("imap-secret"));
        assert!(
            crate::credentials::get_encrypted_credential(&conn, &old_key, "acc1", "password")
                .is_err()
        );
        let date: String = conn
            .query_row("SELECT date FROM emails WHERE id = 'e1'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(date, "2023-01-25T17:56:38-08:00");
        let leftover: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM encrypted_credentials WHERE account_id = 'ai'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(leftover, 0);
        let configs: i64 = conn
            .query_row("SELECT COUNT(*) FROM ai_configs", [], |r| r.get(0))
            .unwrap();
        assert_eq!(configs, 0);
        assert!(!dir.join("mail").join("mail.importing").exists());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn header_dates_parse_with_or_without_a_zone_comment() {
        let expect = |raw: &str, iso: &str| {
            assert_eq!(
                parse_header_date(raw).map(|d| d.to_rfc3339()).as_deref(),
                Some(iso),
                "{raw}"
            )
        };
        expect(
            "Wed, 25 Jan 2023 17:56:38 -0800",
            "2023-01-25T17:56:38-08:00",
        );
        expect(
            "8 Dec 2025 10:14:53 +0900(KST)",
            "2025-12-08T10:14:53+09:00",
        );
        expect(
            "Wed, 3 Jun 2026 03:46:56 +0000 (UTC)",
            "2026-06-03T03:46:56+00:00",
        );
        expect("Wed, 21 Oct 2020 09:12:21 KST", "2020-10-21T09:12:21+09:00");
        expect("Mon, 3 Apr 2006 23:3:20 +0900", "2006-04-03T23:03:20+09:00");
        assert!(parse_header_date("").is_none());
    }

    #[test]
    fn never_replaces_an_existing_store() {
        let dir = std::env::temp_dir().join(format!("legacy-import-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let legacy = dir.join("plain.db");
        let target = dir.join("mail.db");
        legacy_store(&legacy, &[1u8; 32]);
        std::fs::write(&target, b"live store").unwrap();

        assert!(import_legacy_store(&legacy, &target, &[1u8; 32], &[2u8; 32]).is_err());
        assert_eq!(std::fs::read(&target).unwrap(), b"live store");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_wrong_legacy_key_leaves_nothing_behind() {
        let dir = std::env::temp_dir().join(format!("legacy-import-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let legacy = dir.join("plain.db");
        let target = dir.join("mail.db");
        legacy_store(&legacy, &[1u8; 32]);

        assert!(import_legacy_store(&legacy, &target, &[9u8; 32], &[2u8; 32]).is_err());
        assert!(!target.exists());
        assert!(!dir.join("mail.importing").exists());
        std::fs::remove_dir_all(dir).unwrap();
    }
}
