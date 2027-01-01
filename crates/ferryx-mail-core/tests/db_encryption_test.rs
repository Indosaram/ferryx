//! The daemon's mail store is a SQLCipher database (`init_encrypted_database_pool`).
//!
//! A store written before encryption (or by a Maho import) is plaintext; opening it with the
//! key converts it in place, keeps every row, and leaves no plaintext copy beside it.

use ferryx_mail_core::db::migrations::LATEST_SCHEMA_VERSION;
use ferryx_mail_core::db::{init_database, init_database_pool, init_encrypted_database_pool};
use ferryx_mail_core::error::AppError;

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

/// Every file beside the store with its bytes, except the shared-memory index, which holds no data
/// and which SQLite makes for any reader.
fn contents(path: &std::path::Path) -> Vec<(String, Vec<u8>)> {
    let mut files: Vec<_> = std::fs::read_dir(path.parent().unwrap())
        .unwrap()
        .map(|entry| entry.unwrap())
        .map(|entry| {
            (
                entry.file_name().into_string().unwrap(),
                std::fs::read(entry.path()).unwrap(),
            )
        })
        .filter(|(name, bytes)| {
            !name.ends_with("-shm") && !(name.ends_with("-wal") && bytes.is_empty())
        })
        .collect();
    files.sort();
    files
}

fn refused(error: Option<AppError>) {
    match error {
        Some(AppError::SchemaTooNew { found, known }) => {
            assert_eq!(
                (found, known),
                (LATEST_SCHEMA_VERSION + 1, LATEST_SCHEMA_VERSION)
            );
        }
        other => panic!("expected a refusal, got {other:?}"),
    }
}

fn raise_schema(conn: &rusqlite::Connection) {
    conn.execute(
        "INSERT INTO schema_version (version) VALUES (?1)",
        [LATEST_SCHEMA_VERSION + 1],
    )
    .unwrap();
}

#[test]
fn a_fresh_store_has_the_latest_schema_version() {
    let path = temp_db_path("latest");
    let pool = init_database_pool(&path).unwrap();
    let version: i64 = pool
        .get()
        .unwrap()
        .query_row("SELECT MAX(version) FROM schema_version", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(version, LATEST_SCHEMA_VERSION);
}

#[test]
fn an_encrypted_store_of_a_newer_build_is_refused_and_unchanged() {
    let path = temp_db_path("newer-encrypted");
    raise_schema(
        &init_encrypted_database_pool(&path, KEY)
            .unwrap()
            .pool
            .get()
            .unwrap(),
    );
    let before = contents(&path);
    for _ in 0..2 {
        refused(init_encrypted_database_pool(&path, KEY).err());
        assert!(contents(&path) == before, "the refused store changed");
    }
}

#[test]
fn a_plaintext_store_of_a_newer_build_is_refused_before_its_conversion() {
    let path = temp_db_path("newer-plaintext");
    raise_schema(&init_database_pool(&path).unwrap().get().unwrap());
    let before = contents(&path);
    refused(init_encrypted_database_pool(&path, KEY).err());
    refused(init_database_pool(&path).err());
    refused(init_database(&path).err());
    assert!(contents(&path) == before, "the refused store changed");

    // An interrupted conversion left only the backup: it is refused under that name too.
    let backup = path.with_file_name("mail.db.plaintext-backup");
    std::fs::rename(&path, &backup).unwrap();
    let before = contents(&path);
    refused(init_encrypted_database_pool(&path, KEY).err());
    assert!(contents(&path) == before, "the refused backup changed");
}

/// Without an answer about the version nothing may be converted, renamed or replaced.
#[test]
fn a_store_whose_version_cannot_be_read_is_left_alone() {
    let plain = temp_db_path("unread-plaintext");
    drop(init_database_pool(&plain).unwrap());
    let encrypted = temp_db_path("unread-encrypted");
    drop(init_encrypted_database_pool(&encrypted, KEY).unwrap());
    let backup = temp_db_path("unread-backup");
    drop(init_database_pool(&backup).unwrap());
    let kept = backup.with_file_name("mail.db.plaintext-backup");
    std::fs::rename(&backup, &kept).unwrap();

    for (path, file) in [(&plain, &plain), (&encrypted, &encrypted), (&backup, &kept)] {
        let before = std::fs::read(file).unwrap();
        // SQLite cannot open a directory as the write-ahead log, whoever runs this. Taking away the
        // right to read the store would not stop root.
        let log = std::path::PathBuf::from(format!("{}-wal", file.display()));
        std::fs::create_dir(&log).unwrap();
        let result = init_encrypted_database_pool(path, KEY);
        assert!(result.is_err(), "{} was opened", file.display());
        assert!(
            std::fs::read(file).unwrap() == before,
            "{} changed",
            file.display()
        );
        std::fs::remove_dir(&log).unwrap();
        init_encrypted_database_pool(path, KEY).expect("nothing else was in the way");
    }
}

#[test]
fn a_newer_version_only_in_the_write_ahead_log_is_refused_and_unchanged() {
    let source = temp_db_path("newer-wal-source");
    let pool = init_encrypted_database_pool(&source, KEY).unwrap().pool;
    raise_schema(&pool.get().unwrap());
    // Copied while the first connection is open: a phone that died before a checkpoint.
    let path = temp_db_path("newer-wal");
    std::fs::copy(&source, &path).unwrap();
    std::fs::copy(
        source.with_file_name("mail.db-wal"),
        path.with_file_name("mail.db-wal"),
    )
    .unwrap();
    let before = contents(&path);
    assert_eq!(before.len(), 2, "the test needs a log with content");
    refused(init_encrypted_database_pool(&path, KEY).err());
    assert!(contents(&path) == before, "the refused store changed");
}

/// The store as a writer leaves it that was killed inside a transaction, in the journal mode of
/// older builds: changed pages in the file, and the journal that undoes them.
fn killed_writer(name: &str, encrypted: bool, newer: bool) -> std::path::PathBuf {
    let source = temp_db_path(&format!("{name}-source"));
    let pool = if encrypted {
        init_encrypted_database_pool(&source, KEY).unwrap().pool
    } else {
        init_database_pool(&source).unwrap()
    };
    let conn = pool.get().unwrap();
    insert_account(&conn, "kept");
    if newer {
        raise_schema(&conn);
    }
    conn.query_row("PRAGMA journal_mode=DELETE", [], |_| Ok(()))
        .unwrap();
    let committed = std::fs::read(&source).unwrap();
    conn.execute_batch(
        "PRAGMA cache_size=1; BEGIN IMMEDIATE; DELETE FROM accounts; \
         CREATE TABLE filler (data BLOB); \
         INSERT INTO filler SELECT randomblob(4000) FROM \
         (WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 200) \
         SELECT i FROM n);",
    )
    .unwrap();
    let path = temp_db_path(name);
    for file in ["mail.db", "mail.db-journal"] {
        std::fs::copy(source.with_file_name(file), path.with_file_name(file)).unwrap();
    }
    assert!(
        std::fs::read(&path).unwrap() != committed,
        "the test needs a half-written store"
    );
    conn.execute_batch("ROLLBACK").unwrap();
    path
}

#[test]
fn a_store_whose_writer_was_killed_recovers() {
    for (name, encrypted) in [("hot-journal", true), ("hot-journal-plaintext", false)] {
        let path = killed_writer(name, encrypted, false);
        let pool = init_encrypted_database_pool(&path, KEY).unwrap();
        assert!(pool.encrypted);
        let kept: String = pool
            .pool
            .get()
            .unwrap()
            .query_row("SELECT id FROM accounts", [], |row| row.get(0))
            .unwrap();
        assert_eq!(kept, "kept");
    }
}

#[test]
fn a_killed_writers_store_of_a_newer_build_is_recovered_and_refused() {
    for (name, encrypted) in [
        ("hot-journal-newer", true),
        ("hot-journal-newer-plaintext", false),
    ] {
        let path = killed_writer(name, encrypted, true);
        refused(init_encrypted_database_pool(&path, KEY).err());

        // SQLite put back what was committed, and nothing else happened.
        let recovered = contents(&path);
        refused(init_encrypted_database_pool(&path, KEY).err());
        assert!(contents(&path) == recovered, "the refused store changed");
        let conn = rusqlite::Connection::open(&path).unwrap();
        if encrypted {
            conn.pragma_update(None, "key", KEY).unwrap();
        }
        let count = |sql: &str| conn.query_row(sql, [], |row| row.get::<_, i64>(0)).unwrap();
        assert_eq!(count("SELECT count(*) FROM accounts WHERE id = 'kept'"), 1);
        let filler = "SELECT count(*) FROM sqlite_master WHERE name = 'filler'";
        assert_eq!(count(filler), 0);
    }
}
