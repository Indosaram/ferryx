//! The daemon's mail store is a SQLCipher database (`init_encrypted_database_pool`).
//!
//! A store written before encryption (or by a Maho import) is plaintext; opening it with the
//! key converts it in place, keeps every row, and leaves no plaintext copy beside it.

use ferryx_mail_core::db::{init_database_pool, init_encrypted_database_pool};

const KEY: &str = "0f1e2d3c4b5a69788796a5b4c3d2e1f00f1e2d3c4b5a69788796a5b4c3d2e1f0";

fn temp_db_path(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "ferryx-mail-enc-{}-{}-{:?}",
        name,
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default()
    ));
    std::fs::create_dir_all(&dir).expect("temp dir");
    dir.join("mail.db")
}

fn insert_account(conn: &rusqlite::Connection, id: &str) {
    conn.execute(
        "INSERT INTO accounts (id, email, display_name, imap_host, imap_port, imap_encryption, smtp_host, smtp_port, smtp_encryption, username)
         VALUES (?1, ?2, 'User', 'imap.example.com', 993, 'Tls', 'smtp.example.com', 587, 'Tls', 'user')",
        rusqlite::params![id, format!("{id}@example.com")],
    )
    .expect("insert");
}

fn header(path: &std::path::Path) -> Vec<u8> {
    std::fs::read(path).expect("read store")[..16].to_vec()
}

#[test]
fn a_new_store_is_created_encrypted_and_reopens_with_its_key() {
    let path = temp_db_path("new");
    let opened = init_encrypted_database_pool(&path, KEY).expect("open");
    assert!(opened.encrypted);
    insert_account(&opened.pool.get().unwrap(), "acc1");
    drop(opened);

    assert_ne!(
        header(&path),
        b"SQLite format 3\0",
        "the file must not be plaintext SQLite"
    );

    let reopened = init_encrypted_database_pool(&path, KEY).expect("reopen");
    let count: i64 = reopened
        .pool
        .get()
        .unwrap()
        .query_row("SELECT count(*) FROM accounts", [], |row| row.get(0))
        .unwrap();
    assert_eq!(count, 1);
}

#[test]
fn a_plaintext_store_is_converted_in_place_with_every_row() {
    let path = temp_db_path("migrate");
    {
        let plain = init_database_pool(&path).expect("plaintext open");
        let conn = plain.get().unwrap();
        insert_account(&conn, "acc1");
        insert_account(&conn, "acc2");
    }
    assert_eq!(header(&path), b"SQLite format 3\0");

    let opened = init_encrypted_database_pool(&path, KEY).expect("encrypting open");
    assert!(opened.encrypted);
    let count: i64 = opened
        .pool
        .get()
        .unwrap()
        .query_row("SELECT count(*) FROM accounts", [], |row| row.get(0))
        .unwrap();
    assert_eq!(count, 2, "every row survives the conversion");
    drop(opened);

    assert_ne!(header(&path), b"SQLite format 3\0");
    let dir = path.parent().unwrap();
    let leftovers: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| name.contains("plaintext-backup") || name.contains(".encrypting"))
        .collect();
    assert!(
        leftovers.is_empty(),
        "no plaintext copy is left beside the store: {leftovers:?}"
    );
}

#[test]
fn a_store_keyed_differently_is_quarantined_not_overwritten() {
    let path = temp_db_path("wrongkey");
    drop(init_encrypted_database_pool(&path, KEY).expect("open"));
    let other = "ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff";
    let opened = init_encrypted_database_pool(&path, other)
        .expect("a store keyed differently must not block startup");
    assert!(opened.encrypted);
    let dir = path.parent().unwrap();
    let quarantined = std::fs::read_dir(dir)
        .unwrap()
        .filter_map(|entry| entry.ok())
        .any(|entry| entry.file_name().to_string_lossy().contains(".unreadable-"));
    assert!(quarantined, "the old store's bytes are kept for recovery");
}

#[test]
fn an_empty_key_is_refused() {
    let path = temp_db_path("emptykey");
    assert!(init_encrypted_database_pool(&path, "").is_err());
    assert!(!path.exists());
}
