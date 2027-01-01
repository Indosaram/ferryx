pub mod migrations;

use std::ops::{Deref, DerefMut};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

use rusqlite::Connection;

use crate::error::AppError;

/// Opens a single standalone connection to a mail database.
///
/// Used by tooling that owns the file for the duration of one operation, such
/// as the transfer importer. The mail helper itself goes through
/// [`init_database_pool`].
pub fn init_database(db_path: &Path) -> Result<Connection, AppError> {
    if let Some(parent) = db_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    refuse_newer_schema(db_path, None)?;

    let conn = Connection::open(db_path)?;

    conn.execute_batch("PRAGMA journal_mode=WAL;")?;
    conn.execute_batch("PRAGMA foreign_keys=ON;")?;
    conn.execute_batch("PRAGMA synchronous=NORMAL;")?;
    conn.execute_batch("PRAGMA cache_size=-8000;")?;
    conn.execute_batch("PRAGMA temp_store=MEMORY;")?;

    migrations::run_migrations(&conn)?;
    ensure_perf_schema(&conn)?;
    ensure_filtered_emails_au_trigger(&conn)?;
    ensure_performance_indexes(&conn)?;
    ensure_email_perf_indexes(&conn)?;

    Ok(conn)
}

/// Applies idempotent performance indexes and additive columns without bumping
/// the schema migration version number. Safe to run on every open, including
/// legacy databases and partial-schema test fixtures.
pub fn ensure_perf_schema(conn: &Connection) -> Result<(), AppError> {
    if table_exists(conn, "emails") {
        let email_cols: std::collections::HashSet<String> = {
            let mut stmt = conn.prepare("PRAGMA table_info(emails)")?;
            let cols = stmt
                .query_map([], |row| row.get::<_, String>(1))?
                .filter_map(Result::ok)
                .collect();
            cols
        };
        if email_cols.contains("account_id") && email_cols.contains("message_id") {
            conn.execute_batch(
                "CREATE INDEX IF NOT EXISTS idx_emails_account_message_id \
                 ON emails(account_id, message_id) WHERE message_id IS NOT NULL;",
            )?;
        }
        if email_cols.contains("account_id") && email_cols.contains("in_reply_to") {
            conn.execute_batch(
                "CREATE INDEX IF NOT EXISTS idx_emails_account_in_reply_to \
                 ON emails(account_id, in_reply_to) WHERE in_reply_to IS NOT NULL;",
            )?;
        }
    }

    if table_exists(conn, "folders") && !column_exists(conn, "folders", "history_exhausted") {
        if let Err(err) = conn.execute_batch(
            "ALTER TABLE folders ADD COLUMN history_exhausted INTEGER NOT NULL DEFAULT 0;",
        ) {
            if !err.to_string().contains("duplicate column") {
                return Err(AppError::Database(err));
            }
        }
    }

    Ok(())
}

fn emails_has_columns(conn: &Connection, columns: &[&str]) -> bool {
    if !table_exists(conn, "emails") {
        return false;
    }
    columns
        .iter()
        .all(|column| column_exists(conn, "emails", column))
}

/// Idempotently installs covering and partial performance indexes for email
/// folder counts and body-fetch backfill without colliding with schema
/// migration version numbers.
pub fn ensure_email_perf_indexes(conn: &Connection) -> Result<(), AppError> {
    if emails_has_columns(conn, &["folder_id", "is_read"]) {
        conn.execute_batch(
            "CREATE INDEX IF NOT EXISTS idx_emails_folder_unread_count
                ON emails(folder_id, is_read);",
        )?;
    }
    if emails_has_columns(
        conn,
        &["account_id", "date", "uid", "body_fetched_at", "is_draft"],
    ) {
        conn.execute_batch(
            "CREATE INDEX IF NOT EXISTS idx_emails_acc_unfetched_date
                ON emails(account_id, date DESC, uid)
                WHERE body_fetched_at IS NULL AND is_draft = 0;",
        )?;
    }
    Ok(())
}

/// Upgrades the legacy unfiltered `emails_au` FTS5 trigger idempotently so
/// updates to non-FTS columns (`is_read`, `is_starred`, `folder_id`, `date`,
/// etc.) do not re-tokenize and re-index `body_text` twice.
pub fn ensure_filtered_emails_au_trigger(conn: &Connection) -> Result<(), AppError> {
    let has_fts: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'emails')
                AND EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'emails_fts')",
            [],
            |row| row.get(0),
        )
        .unwrap_or(false);
    if !has_fts {
        return Ok(());
    }
    let current_sql: Option<String> = conn
        .query_row(
            "SELECT sql FROM sqlite_master WHERE type = 'trigger' AND name = 'emails_au'",
            [],
            |row| row.get(0),
        )
        .ok()
        .flatten();
    if let Some(sql) = current_sql.as_deref() {
        let lower = sql.to_ascii_lowercase();
        if lower.contains("after update of subject, from_address, from_name, snippet, body_text")
            && lower.contains("when old.subject is not new.subject")
        {
            return Ok(());
        }
    }
    conn.execute_batch(
        "DROP TRIGGER IF EXISTS emails_au;
         CREATE TRIGGER emails_au
         AFTER UPDATE OF subject, from_address, from_name, snippet, body_text ON emails
         WHEN OLD.subject IS NOT NEW.subject
           OR OLD.from_address IS NOT NEW.from_address
           OR OLD.from_name IS NOT NEW.from_name
           OR OLD.snippet IS NOT NEW.snippet
           OR OLD.body_text IS NOT NEW.body_text
         BEGIN
             INSERT INTO emails_fts(emails_fts, rowid, subject, from_address, from_name, snippet, body_text)
             VALUES ('delete', OLD.rowid, OLD.subject, OLD.from_address, OLD.from_name, OLD.snippet, OLD.body_text);
             INSERT INTO emails_fts(rowid, subject, from_address, from_name, snippet, body_text)
             VALUES (NEW.rowid, NEW.subject, NEW.from_address, NEW.from_name, NEW.snippet, NEW.body_text);
         END;",
    )?;
    Ok(())
}

fn table_exists(conn: &Connection, table: &str) -> bool {
    conn.query_row(
        "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1",
        rusqlite::params![table],
        |_| Ok(()),
    )
    .is_ok()
}

fn column_exists(conn: &Connection, table: &str, column: &str) -> bool {
    let quoted = table.replace('\'', "''");
    conn.prepare(&format!(
        "SELECT 1 FROM pragma_table_info('{quoted}') WHERE name = ?1"
    ))
    .and_then(|mut stmt| stmt.exists(rusqlite::params![column]))
    .unwrap_or(false)
}

/// Installs idempotent secondary/partial indexes after migrations.
///
/// Guarded by table and column checks so partial or legacy test schemas never fail.
pub fn ensure_performance_indexes(conn: &Connection) -> Result<(), AppError> {
    if table_exists(conn, "pending_mutations") {
        if column_exists(conn, "pending_mutations", "account_id")
            && column_exists(conn, "pending_mutations", "folder_path")
            && column_exists(conn, "pending_mutations", "email_uid")
            && column_exists(conn, "pending_mutations", "calendar_event_id")
            && column_exists(conn, "pending_mutations", "payload_json")
        {
            conn.execute_batch(
                "CREATE INDEX IF NOT EXISTS idx_pending_mutations_mail_lookup
                 ON pending_mutations(account_id, folder_path, email_uid)
                 WHERE calendar_event_id IS NULL
                   AND (CASE WHEN payload_json IS NOT NULL AND json_valid(payload_json)
                        THEN COALESCE(json_extract(payload_json, '$.dead_letter'), 0)
                        ELSE 0 END) = 0;",
            )?;
        }
        if column_exists(conn, "pending_mutations", "account_id")
            && column_exists(conn, "pending_mutations", "payload_json")
        {
            conn.execute_batch(
                "CREATE INDEX IF NOT EXISTS idx_pending_mutations_rule_origin
                 ON pending_mutations(
                     account_id,
                     json_extract(payload_json, '$.message_key'),
                     json_extract(payload_json, '$.rule_id'),
                     json_extract(payload_json, '$.rule_revision')
                 )
                 WHERE payload_json IS NOT NULL AND json_valid(payload_json);",
            )?;
        }
    }

    if table_exists(conn, "agent_messages")
        && column_exists(conn, "agent_messages", "session_id")
        && column_exists(conn, "agent_messages", "created_at")
    {
        conn.execute_batch(
            "CREATE INDEX IF NOT EXISTS idx_agent_messages_session_created
             ON agent_messages(session_id, created_at);",
        )?;
    }

    Ok(())
}

/// The one connection to a mail database, shared by every caller.
///
/// The mail helper is a single process owning a single database, so a pool of
/// interchangeable connections buys nothing and costs a whole class of
/// handover bugs. One connection behind a mutex is the whole contract.
///
/// Cloning shares the same connection.
#[derive(Clone)]
pub struct DbPool(Arc<Mutex<Connection>>);

/// Exclusive access to the shared connection. Derefs to [`Connection`], so
/// call sites keep the `let conn = pool.get()?; service::foo(&conn, ..)` shape.
///
/// This is a `std::sync::MutexGuard`, hence `!Send`: it must not be held across
/// an `.await`. Scope it in a block when async code follows.
pub struct DbConnection<'a>(MutexGuard<'a, Connection>);

impl Deref for DbConnection<'_> {
    type Target = Connection;

    fn deref(&self) -> &Connection {
        &self.0
    }
}

impl DerefMut for DbConnection<'_> {
    fn deref_mut(&mut self) -> &mut Connection {
        &mut self.0
    }
}

impl DbPool {
    fn new(conn: Connection) -> Self {
        Self(Arc::new(Mutex::new(conn)))
    }

    /// Waits for the shared connection and hands it out.
    ///
    /// Poisoning is recovered from deliberately: a thread that panicked while
    /// holding the connection has already had its `Transaction` rolled back by
    /// `Drop` during unwinding, and refusing every later query would turn one
    /// panicking mail operation into a dead helper process.
    pub fn get(&self) -> Result<DbConnection<'_>, AppError> {
        Ok(DbConnection(
            self.0
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()),
        ))
    }
}

pub type SqlitePool = DbPool;

/// Contention window against writers outside this process (a backup tool, an
/// interrupted previous run still flushing). Within the process the mutex
/// already serializes access.
const POOL_BUSY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// Names the failing step and carries SQLite's own codes, so a caller such as
/// the mail helper can tell lock contention apart from a key mismatch instead
/// of logging a bare "database is locked".
fn db_step_error(step: &str, db_path: &Path, err: &rusqlite::Error) -> AppError {
    let codes = match err {
        rusqlite::Error::SqliteFailure(ffi_err, _) => format!(
            " [sqlite code={:?} extended={}]",
            ffi_err.code, ffi_err.extended_code
        ),
        _ => String::new(),
    };
    AppError::Internal(format!(
        "database {step} failed for {}{codes}: {err}",
        db_path.display()
    ))
}

/// Puts the database into WAL mode, tolerating a concurrent converter.
///
/// `PRAGMA journal_mode=WAL` needs an exclusive lock and, unlike ordinary
/// statements, never goes through SQLite's busy handler: when another process
/// holds the database it returns `SQLITE_BUSY` immediately, no matter how long
/// `busy_timeout` is. The conversion only has to happen once per database, so a
/// busy answer is retried for a short while and the mode another writer
/// installed is accepted.
fn ensure_wal_journal(conn: &Connection, db_path: &Path) -> Result<(), AppError> {
    const ATTEMPTS: u32 = 20;
    const RETRY_DELAY: std::time::Duration = std::time::Duration::from_millis(25);

    let mut last_busy: Option<rusqlite::Error> = None;
    for attempt in 0..ATTEMPTS {
        match conn.query_row("PRAGMA journal_mode=WAL;", [], |row| {
            row.get::<_, String>(0)
        }) {
            Ok(mode) if mode.eq_ignore_ascii_case("wal") => return Ok(()),
            Ok(_) => {}
            Err(err) => {
                let busy = matches!(
                    &err,
                    rusqlite::Error::SqliteFailure(ffi_err, _)
                        if ffi_err.code == rusqlite::ErrorCode::DatabaseBusy
                            || ffi_err.code == rusqlite::ErrorCode::DatabaseLocked
                );
                if !busy {
                    return Err(db_step_error("journal_mode=WAL", db_path, &err));
                }
                last_busy = Some(err);
            }
        }

        match conn.query_row("PRAGMA journal_mode;", [], |row| row.get::<_, String>(0)) {
            Ok(mode) if mode.eq_ignore_ascii_case("wal") => return Ok(()),
            Ok(_) => {}
            Err(err) => return Err(db_step_error("journal_mode read", db_path, &err)),
        }

        if attempt + 1 < ATTEMPTS {
            std::thread::sleep(RETRY_DELAY);
        }
    }

    match last_busy {
        Some(err) => Err(db_step_error("journal_mode=WAL", db_path, &err)),
        None => Err(AppError::Internal(format!(
            "database {} stayed out of WAL mode after {ATTEMPTS} attempts",
            db_path.display()
        ))),
    }
}

/// Names the platform's native VFS explicitly through a URI filename.
///
/// The mail helper is a Chromium process, and Chromium installs its own SQLite
/// VFS as the default one. Naming the VFS keeps every launch of the helper
/// opening the file the same way regardless of what the surrounding process
/// installed. Windows has no `unix` VFS (opening with it fails with "no such
/// vfs"), so it names SQLite's `win32` VFS instead.
fn vfs_uri(db_path: &Path) -> String {
    #[cfg(windows)]
    const NATIVE_VFS: &str = "win32";
    #[cfg(not(windows))]
    const NATIVE_VFS: &str = "unix";
    let path = db_path.to_string_lossy().replace('\\', "/");
    let path = if path.as_bytes().get(1) == Some(&b':') {
        format!("/{path}")
    } else {
        path
    };
    format!(
        "file:{}?vfs={NATIVE_VFS}",
        path.replace('%', "%25")
            .replace('?', "%3f")
            .replace('#', "%23")
    )
}

fn open_flags() -> rusqlite::OpenFlags {
    rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE
        | rusqlite::OpenFlags::SQLITE_OPEN_CREATE
        | rusqlite::OpenFlags::SQLITE_OPEN_URI
        | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX
}

/// Opens `db_path` and gives writers a contention window.
fn open_mail_database(db_path: &Path) -> Result<Connection, AppError> {
    let conn = Connection::open_with_flags(vfs_uri(db_path), open_flags())
        .map_err(|e| db_step_error("open", db_path, &e))?;
    conn.busy_timeout(POOL_BUSY_TIMEOUT)
        .map_err(|e| db_step_error("busy_timeout", db_path, &e))?;
    Ok(conn)
}

/// SQLite reads the header lazily, on the first page read. This forces that
/// read so a damaged file surfaces here instead of inside a later step.
fn probe_readable(conn: &Connection) -> Result<(), rusqlite::Error> {
    conn.query_row("SELECT count(*) FROM sqlite_master;", [], |row| {
        row.get::<_, i64>(0)
    })
    .map(|_| ())
}

fn is_not_a_database(err: &rusqlite::Error) -> bool {
    matches!(
        err,
        rusqlite::Error::SqliteFailure(ffi_err, _)
            if ffi_err.code == rusqlite::ErrorCode::NotADatabase
    )
}

/// Moves aside a file that SQLite refuses to read as a database.
///
/// The file keeps its bytes under a timestamped name so it can be inspected or
/// recovered later; the write-ahead sidecars belong to it and are dropped.
fn quarantine_unreadable_database(db_path: &Path) -> Result<PathBuf, AppError> {
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|since| since.as_secs())
        .unwrap_or_default();
    let mut quarantined = db_path.as_os_str().to_os_string();
    quarantined.push(format!(".unreadable-{stamp}"));
    let quarantined = PathBuf::from(quarantined);
    std::fs::rename(db_path, &quarantined)?;
    for suffix in ["-wal", "-shm"] {
        let mut sidecar = db_path.as_os_str().to_os_string();
        sidecar.push(suffix);
        let sidecar = PathBuf::from(sidecar);
        if sidecar.exists() {
            std::fs::remove_file(&sidecar)?;
        }
    }
    Ok(quarantined)
}

/// Returns a connection to a database SQLite can actually read.
///
/// A truncated file, a half-written copy, or a database left behind by a build
/// that encrypted the whole file answers every open with `NotADatabase`. Mail
/// content is a re-syncable cache of the server, so such a file is quarantined
/// and a fresh database takes its place; leaving it in place would crash-loop
/// the mail helper forever.
fn open_setup_connection(db_path: &Path) -> Result<Connection, AppError> {
    let conn = open_mail_database(db_path)?;
    match probe_readable(&conn) {
        Ok(()) => return Ok(conn),
        Err(err) if is_not_a_database(&err) => {
            drop(conn);
            let quarantined = quarantine_unreadable_database(db_path)?;
            log::error!(
                "file {} is not a readable database; moved to {} and recreating",
                db_path.display(),
                quarantined.display()
            );
        }
        Err(err) => return Err(db_step_error("header read", db_path, &err)),
    }

    let conn = open_mail_database(db_path)?;
    probe_readable(&conn).map_err(|e| db_step_error("header read", db_path, &e))?;
    Ok(conn)
}

/// Opens the one connection the caller will use for the whole database's life.
///
/// This opens the database as plain SQLite: tooling, tests and transfer imports use it. The
/// daemon's mail store goes through [`init_encrypted_database_pool`]. Secrets inside either
/// are additionally encrypted per field by the credential store.
pub fn init_database_pool(db_path: &Path) -> Result<SqlitePool, AppError> {
    if let Some(parent) = db_path.parent() {
        std::fs::create_dir_all(parent)?;
    }

    refuse_newer_schema(db_path, None)?;
    let conn = open_setup_connection(db_path)?;
    finish_pool_setup(conn, db_path)
}

/// Refuses a store a newer build wrote, before anything that could change the file.
///
/// The check has its own read-only connection, which also leaves the write-ahead log alone when it
/// closes. Content that is no database under this key (plain text, another key, damage) is an
/// answer, and opening it decides what to do. Any other failure is none, and then the store may not
/// be opened: that could convert, migrate or replace it.
///
/// A store whose writer was killed can need SQLite's own recovery before anything can be read: a
/// rollback journal put back, or a log without its index. Only a writable connection may do that.
fn refuse_newer_schema(db_path: &Path, key: Option<&str>) -> Result<(), AppError> {
    if !db_path.exists() {
        return Ok(());
    }
    use rusqlite::{ffi, OpenFlags};
    let read = |access: OpenFlags| -> rusqlite::Result<Connection> {
        let conn = Connection::open_with_flags(
            vfs_uri(db_path),
            access | OpenFlags::SQLITE_OPEN_URI | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        conn.set_db_config(
            rusqlite::config::DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE,
            true,
        )?;
        conn.busy_timeout(POOL_BUSY_TIMEOUT)?;
        if let Some(key) = key {
            set_store_key(&conn, key)?;
        }
        probe_readable(&conn)?;
        Ok(conn)
    };
    let needs_recovery = |error: &rusqlite::Error| {
        matches!(error, rusqlite::Error::SqliteFailure(failure, _) if matches!(
            failure.extended_code,
            ffi::SQLITE_READONLY_ROLLBACK
                | ffi::SQLITE_READONLY_RECOVERY
                | ffi::SQLITE_READONLY_CANTINIT
        ))
    };
    let opened = match read(OpenFlags::SQLITE_OPEN_READ_ONLY) {
        Err(error) if needs_recovery(&error) => read(OpenFlags::SQLITE_OPEN_READ_WRITE),
        opened => opened,
    };
    match opened {
        Ok(conn) => migrations::check_schema_version(&conn),
        Err(error) if is_not_a_database(&error) => Ok(()),
        Err(error) => Err(db_step_error("schema version check", db_path, &error)),
    }
}

/// Journal mode, connection pragmas and migrations on the one setup connection.
fn finish_pool_setup(conn: Connection, db_path: &Path) -> Result<SqlitePool, AppError> {
    ensure_wal_journal(&conn, db_path)?;
    conn.execute_batch(
        "PRAGMA foreign_keys=ON;\
         PRAGMA synchronous=NORMAL;\
         PRAGMA cache_size=-8000;\
         PRAGMA temp_store=MEMORY;",
    )
    .map_err(|e| db_step_error("connection pragmas", db_path, &e))?;

    migrations::run_migrations(&conn)?;
    ensure_perf_schema(&conn)?;
    ensure_filtered_emails_au_trigger(&conn)?;
    ensure_performance_indexes(&conn)?;
    ensure_email_perf_indexes(&conn)?;

    // Fold the schema the migrations just wrote into the database file itself.
    // With one long-lived connection nothing else would ever checkpoint, so the
    // main file would stay at its 4 KiB header while a multi-megabyte WAL
    // carried every page — and a crash before any later checkpoint would leave
    // exactly that pair on disk.
    let _ = conn.query_row("PRAGMA wal_checkpoint(TRUNCATE);", [], |_| Ok(()));

    Ok(DbPool::new(conn))
}

/// The store [`init_encrypted_database_pool`] opened.
pub struct EncryptedPool {
    pub pool: SqlitePool,
    /// `false` only when an existing plaintext store could not be converted this time: the
    /// store then stays plaintext for this run (nothing is lost) and the conversion is
    /// retried on the next open.
    pub encrypted: bool,
}

/// The first 16 bytes of every plaintext SQLite database file.
const PLAINTEXT_HEADER: &[u8; 16] = b"SQLite format 3\0";

/// Whether the SQLite in this process is SQLCipher (the `key` pragma is otherwise ignored).
fn sqlcipher_available(conn: &Connection) -> bool {
    conn.query_row("PRAGMA cipher_version;", [], |row| row.get::<_, String>(0))
        .map(|version| !version.is_empty())
        .unwrap_or(false)
}

/// Sets the SQLCipher passphrase on a fresh connection, before its first page read.
///
/// Left to SQLCipher, the first use of OpenSSL registers an exit handler that frees its state
/// while worker threads may still be reading a store, which crashes the exiting process.
/// `openssl_sys::init` initializes it without that handler.
pub(crate) fn set_store_key(conn: &Connection, key: &str) -> rusqlite::Result<()> {
    openssl_sys::init();
    conn.pragma_update(None, "key", key)
}

fn open_keyed_database(db_path: &Path, key: &str) -> Result<Connection, AppError> {
    let conn = open_mail_database(db_path)?;
    set_store_key(&conn, key).map_err(|e| db_step_error("key", db_path, &e))?;
    Ok(conn)
}

/// Whether `db_path` is a plaintext SQLite database (its header says so and it reads).
fn is_plaintext_database(db_path: &Path) -> bool {
    use std::io::Read;
    let mut header = [0u8; 16];
    let read = std::fs::File::open(db_path).and_then(|mut file| file.read_exact(&mut header));
    let header_ok = read.is_ok() && &header == PLAINTEXT_HEADER;
    header_ok
        && open_mail_database(db_path)
            .map(|conn| probe_readable(&conn).is_ok())
            .unwrap_or(false)
}

/// `<db_path><suffix>`, beside the store.
fn sibling(db_path: &Path, suffix: &str) -> PathBuf {
    let mut name = db_path.as_os_str().to_os_string();
    name.push(suffix);
    PathBuf::from(name)
}

/// Removes `path` and its `-wal`/`-shm`/`-journal` sidecars, ignoring the ones that are absent.
fn remove_database_files(path: &Path) {
    let _ = std::fs::remove_file(path);
    for suffix in ["-wal", "-shm", "-journal"] {
        let _ = std::fs::remove_file(sibling(path, suffix));
    }
}

/// Renames `from` and whichever of its sidecars exist to `to` (and `to`'s sidecars).
fn rename_database_files(from: &Path, to: &Path) -> std::io::Result<()> {
    std::fs::rename(from, to)?;
    for suffix in ["-wal", "-shm"] {
        let sidecar = sibling(from, suffix);
        if sidecar.exists() {
            std::fs::rename(&sidecar, sibling(to, suffix))?;
        }
    }
    Ok(())
}

/// Row count of every ordinary table, to prove a copy carried every row.
fn table_counts(conn: &Connection) -> Result<Vec<(String, i64)>, rusqlite::Error> {
    let names: Vec<String> = conn
        .prepare(
            "SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%' \
             AND sql NOT LIKE 'CREATE VIRTUAL TABLE%' ORDER BY name",
        )?
        .query_map([], |row| row.get(0))?
        .collect::<Result<_, _>>()?;
    names
        .into_iter()
        .map(|name| {
            let quoted = name.replace('"', "\"\"");
            let count =
                conn.query_row(&format!("SELECT count(*) FROM \"{quoted}\""), [], |row| {
                    row.get(0)
                })?;
            Ok((name, count))
        })
        .collect()
}

/// Opens `path` with `key` and proves it holds `expected` (header, integrity, every row).
fn verify_encrypted_copy(
    path: &Path,
    key: &str,
    expected: &[(String, i64)],
) -> Result<(), AppError> {
    let conn = open_keyed_database(path, key)?;
    probe_readable(&conn).map_err(|e| db_step_error("encrypted copy read", path, &e))?;
    let check: String = conn
        .query_row("PRAGMA quick_check;", [], |row| row.get(0))
        .map_err(|e| db_step_error("encrypted copy check", path, &e))?;
    if check != "ok" {
        return Err(AppError::Internal(format!(
            "encrypted copy failed its integrity check: {check}"
        )));
    }
    let counts =
        table_counts(&conn).map_err(|e| db_step_error("encrypted copy count", path, &e))?;
    if counts != expected {
        return Err(AppError::Internal(
            "encrypted copy does not hold every row of the plaintext store".into(),
        ));
    }
    Ok(())
}

/// Converts the plaintext store at `db_path` to a SQLCipher store keyed with `key`, in place.
///
/// The plaintext file is exported into a fresh encrypted sibling (`sqlcipher_export`), the copy
/// is verified row for row, and only then are the files swapped. The plaintext original is
/// kept as `<db>.plaintext-backup` until the swapped-in store has opened and verified again,
/// then removed. Any failure before that point leaves the plaintext store where it was.
///
/// Removing the plaintext file does not scrub its blocks: a copy can survive on disk (SSD
/// wear-levelling, snapshots, backups) until overwritten.
pub fn encrypt_plaintext_database(db_path: &Path, key: &str) -> Result<(), AppError> {
    let encrypting = sibling(db_path, ".encrypting");
    let backup = sibling(db_path, ".plaintext-backup");
    remove_database_files(&encrypting);
    let expected = {
        let plain = open_mail_database(db_path)?;
        if !sqlcipher_available(&plain) {
            return Err(AppError::Internal(
                "this build's SQLite has no SQLCipher".into(),
            ));
        }
        // Fold the WAL in so the file on disk is the whole store before it is swapped away.
        let _ = plain.query_row("PRAGMA wal_checkpoint(TRUNCATE);", [], |_| Ok(()));
        let expected =
            table_counts(&plain).map_err(|e| db_step_error("plaintext count", db_path, &e))?;
        let export = (|| -> Result<(), rusqlite::Error> {
            plain.execute(
                "ATTACH DATABASE ?1 AS ferryx_encrypted KEY ?2",
                rusqlite::params![encrypting.to_string_lossy().into_owned(), key],
            )?;
            plain.query_row("SELECT sqlcipher_export('ferryx_encrypted');", [], |_| {
                Ok(())
            })?;
            plain.execute_batch("DETACH DATABASE ferryx_encrypted;")
        })();
        if let Err(err) = export {
            drop(plain);
            remove_database_files(&encrypting);
            return Err(db_step_error("sqlcipher_export", db_path, &err));
        }
        expected
    };
    if let Err(err) = verify_encrypted_copy(&encrypting, key, &expected) {
        remove_database_files(&encrypting);
        return Err(err);
    }
    // Swap. A leftover backup from an interrupted earlier run is replaced: the live store
    // is the newer plaintext.
    remove_database_files(&backup);
    rename_database_files(db_path, &backup)?;
    if let Err(err) = rename_database_files(&encrypting, db_path) {
        let _ = rename_database_files(&backup, db_path);
        remove_database_files(&encrypting);
        return Err(AppError::Io(err));
    }
    if let Err(err) = verify_encrypted_copy(db_path, key, &expected) {
        remove_database_files(db_path);
        let _ = rename_database_files(&backup, db_path);
        return Err(err);
    }
    remove_database_files(&backup);
    Ok(())
}

/// Opens the store at `db_path` encrypted with SQLCipher under the passphrase `key`.
///
/// A missing store is created encrypted. An existing plaintext store (written before the store
/// was encrypted, or by a Maho import) is converted in place by
/// [`encrypt_plaintext_database`]; if that conversion fails the plaintext store is opened as is
/// for this run ([`EncryptedPool::encrypted`] is `false`) and nothing is lost. A file that
/// opens neither with the key nor as plaintext (damage, or a different key) is quarantined
/// beside the store, like [`init_database_pool`] does, and a fresh encrypted store replaces it.
pub fn init_encrypted_database_pool(db_path: &Path, key: &str) -> Result<EncryptedPool, AppError> {
    if key.is_empty() {
        return Err(AppError::Validation("the mail store key is empty".into()));
    }
    if let Some(parent) = db_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    // A crash between the two renames of a conversion leaves only the backup.
    let backup = sibling(db_path, ".plaintext-backup");
    let existing = if db_path.exists() { db_path } else { &backup };
    refuse_newer_schema(existing, Some(key))?;
    refuse_newer_schema(existing, None)?;
    if !db_path.exists() && backup.exists() {
        rename_database_files(&backup, db_path)?;
    }

    let conn = open_keyed_database(db_path, key)?;
    if !sqlcipher_available(&conn) {
        return Err(AppError::Internal(
            "this build's SQLite has no SQLCipher; the mail store stays closed".into(),
        ));
    }
    match probe_readable(&conn) {
        Ok(()) => {
            // A finished conversion whose backup removal was interrupted.
            remove_database_files(&backup);
            return Ok(EncryptedPool {
                pool: finish_pool_setup(conn, db_path)?,
                encrypted: true,
            });
        }
        Err(err) if is_not_a_database(&err) => drop(conn),
        Err(err) => return Err(db_step_error("header read", db_path, &err)),
    }

    if is_plaintext_database(db_path) {
        return match encrypt_plaintext_database(db_path, key) {
            Ok(()) => {
                log::info!("mail store {} is now encrypted", db_path.display());
                let conn = open_keyed_database(db_path, key)?;
                probe_readable(&conn).map_err(|e| db_step_error("header read", db_path, &e))?;
                Ok(EncryptedPool {
                    pool: finish_pool_setup(conn, db_path)?,
                    encrypted: true,
                })
            }
            Err(err) => {
                log::error!(
                    "mail store {} could not be encrypted, keeping it plaintext for this run: {err}",
                    db_path.display()
                );
                let conn = open_setup_connection(db_path)?;
                Ok(EncryptedPool {
                    pool: finish_pool_setup(conn, db_path)?,
                    encrypted: false,
                })
            }
        };
    }

    let quarantined = quarantine_unreadable_database(db_path)?;
    log::error!(
        "file {} opens neither with the mail store key nor as plaintext; moved to {} and recreating",
        db_path.display(),
        quarantined.display()
    );
    let conn = open_keyed_database(db_path, key)?;
    probe_readable(&conn).map_err(|e| db_step_error("header read", db_path, &e))?;
    Ok(EncryptedPool {
        pool: finish_pool_setup(conn, db_path)?,
        encrypted: true,
    })
}

#[cfg(test)]
mod tests {
    use super::{
        ensure_performance_indexes, init_database, init_database_pool, remove_database_files,
    };
    use rusqlite::Connection;

    fn setup_test_db() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("PRAGMA journal_mode=WAL;").unwrap();
        conn.execute_batch("PRAGMA foreign_keys=ON;").unwrap();
        crate::db::migrations::run_migrations(&conn).unwrap();
        conn
    }

    #[cfg(unix)]
    static EXIT_STORE: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();

    #[cfg(unix)]
    extern "C" fn read_store_at_exit() {
        let store = EXIT_STORE.get().unwrap();
        let conn = super::open_keyed_database(store, "key").unwrap();
        super::probe_readable(&conn).unwrap();
        std::fs::write(super::sibling(store, ".read"), "").unwrap();
    }

    /// Exit handlers run last registered first, so one registered before the first store runs
    /// after any that OpenSSL added: what a worker thread still running at exit would see.
    #[cfg(unix)]
    #[test]
    fn a_store_stays_readable_while_the_process_exits() {
        const CHILD: &str = "FERRYX_MAIL_EXIT_STORE";
        extern "C" {
            fn atexit(callback: extern "C" fn()) -> std::ffi::c_int;
        }
        if let Some(store) = std::env::var_os(CHILD) {
            let store = EXIT_STORE.get_or_init(|| store.into());
            // SAFETY: the callback takes nothing and aborts instead of unwinding.
            assert_eq!(unsafe { atexit(read_store_at_exit) }, 0);
            super::init_encrypted_database_pool(store, "key").unwrap();
            std::process::exit(0);
        }
        let dir = std::env::temp_dir().join(format!("fx-mail-exit-{}", uuid::Uuid::new_v4()));
        let store = dir.join("mail.db");
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "db::tests::a_store_stays_readable_while_the_process_exits",
                "--nocapture",
            ])
            .env(CHILD, &store)
            .output()
            .unwrap();
        let read = super::sibling(&store, ".read").exists();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(
            output.status.success() && read,
            "{}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn vfs_uri_names_native_vfs_and_escapes_reserved_characters() {
        let uri = super::vfs_uri(std::path::Path::new("/tmp/a?b#c%d.db"));
        #[cfg(not(windows))]
        assert_eq!(uri, "file:/tmp/a%3fb%23c%25d.db?vfs=unix");
        #[cfg(windows)]
        assert!(uri.ends_with("?vfs=win32"), "{uri}");
    }

    #[cfg(windows)]
    #[test]
    fn vfs_uri_uses_absolute_drive_path_on_windows() {
        let uri = super::vfs_uri(std::path::Path::new(r"C:\Users\me\mail.db"));
        assert_eq!(uri, "file:/C:/Users/me/mail.db?vfs=win32");
    }

    #[test]
    fn test_schema_creation() {
        let conn = setup_test_db();
        let tables: Vec<String> = conn
            .prepare("SELECT name FROM sqlite_master WHERE type='table' ORDER BY name")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();

        assert!(tables.contains(&"accounts".to_string()));
        assert!(tables.contains(&"emails".to_string()));
        assert!(tables.contains(&"folders".to_string()));
        assert!(tables.contains(&"attachments".to_string()));
        assert!(tables.contains(&"ai_configs".to_string()));
    }

    #[test]
    fn test_account_crud() {
        let conn = setup_test_db();

        conn.execute(
            "INSERT INTO accounts (id, email, display_name, imap_host, imap_port, imap_encryption, smtp_host, smtp_port, smtp_encryption, username)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            rusqlite::params![
                "acc1",
                "test@example.com",
                "Test User",
                "imap.example.com",
                993,
                "Tls",
                "smtp.example.com",
                587,
                "StartTls",
                "test@example.com"
            ],
        )
        .unwrap();

        let email: String = conn
            .query_row(
                "SELECT email FROM accounts WHERE id = ?1",
                ["acc1"],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(email, "test@example.com");

        conn.execute("DELETE FROM accounts WHERE id = ?1", ["acc1"])
            .unwrap();
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM accounts", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 0);
    }

    #[test]
    fn test_email_fts5_search() {
        let conn = setup_test_db();

        conn.execute(
            "INSERT INTO accounts (id, email, display_name, imap_host, imap_port, imap_encryption, smtp_host, smtp_port, smtp_encryption, username)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            rusqlite::params![
                "acc1",
                "test@example.com",
                "Test",
                "imap.test.com",
                993,
                "Tls",
                "smtp.test.com",
                587,
                "Tls",
                "test"
            ],
        )
        .unwrap();

        conn.execute(
            "INSERT INTO folders (id, account_id, name, path, folder_type)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            rusqlite::params!["fold1", "acc1", "INBOX", "INBOX", "inbox"],
        )
        .unwrap();

        conn.execute(
            "INSERT INTO emails (id, account_id, folder_id, uid, message_id, in_reply_to, subject, from_address, from_name, to_addresses, cc_addresses, bcc_addresses, date, snippet, is_read, is_starred, is_draft, has_attachments, body_text, body_html, raw_size)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21)",
            rusqlite::params![
                "em1",
                "acc1",
                "fold1",
                1_i64,
                "<msg1@test.com>",
                Option::<String>::None,
                "Important Meeting",
                "john@test.com",
                "John Doe",
                "[\"recipient@test.com\"]",
                Option::<String>::None,
                Option::<String>::None,
                "2024-01-15T10:00:00Z",
                "Let's discuss the project",
                false,
                false,
                false,
                false,
                "Let's discuss the project timeline",
                Option::<String>::None,
                1234_i64
            ],
        )
        .unwrap();

        let results: Vec<String> = conn
            .prepare(
                "SELECT e.subject
                 FROM emails e
                 JOIN emails_fts fts ON fts.rowid = e.rowid
                 WHERE emails_fts MATCH ?1",
            )
            .unwrap()
            .query_map(["project"], |row| row.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();

        assert_eq!(results.len(), 1);
        assert_eq!(results[0], "Important Meeting");
    }

    #[test]
    fn test_cascade_delete() {
        let conn = setup_test_db();

        conn.execute(
            "INSERT INTO accounts (id, email, display_name, imap_host, imap_port, imap_encryption, smtp_host, smtp_port, smtp_encryption, username)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            rusqlite::params![
                "acc1",
                "test@test.com",
                "Test",
                "imap.test.com",
                993,
                "Tls",
                "smtp.test.com",
                587,
                "Tls",
                "test"
            ],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO folders (id, account_id, name, path, folder_type) VALUES (?1, ?2, ?3, ?4, ?5)",
            rusqlite::params!["f1", "acc1", "INBOX", "INBOX", "inbox"],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO emails (id, account_id, folder_id, uid, message_id, in_reply_to, subject, from_address, from_name, to_addresses, cc_addresses, bcc_addresses, date, snippet, is_read, is_starred, is_draft, has_attachments, body_text, body_html, raw_size, body_fetched_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21, ?22)",
            rusqlite::params![
                "e1",
                "acc1",
                "f1",
                1_i64,
                "<msg@test.com>",
                Option::<String>::None,
                "Test",
                "sender@test.com",
                Option::<String>::None,
                "[\"recipient@test.com\"]",
                Option::<String>::None,
                Option::<String>::None,
                "2024-01-01T00:00:00Z",
                "snippet",
                false,
                false,
                false,
                false,
                Option::<String>::None,
                Option::<String>::None,
                2048_i64,
                Option::<String>::None
            ],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO attachments (id, email_id, part_id, filename, mime_type, size) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            rusqlite::params!["att1", "e1", "1", "file.pdf", "application/pdf", 1024],
        )
        .unwrap();

        conn.execute("DELETE FROM accounts WHERE id = ?1", ["acc1"])
            .unwrap();

        let folder_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM folders", [], |row| row.get(0))
            .unwrap();
        let email_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM emails", [], |row| row.get(0))
            .unwrap();
        let att_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM attachments", [], |row| row.get(0))
            .unwrap();

        assert_eq!(folder_count, 0);
        assert_eq!(email_count, 0);
        assert_eq!(att_count, 0);
    }

    #[test]
    fn test_body_fetched_at_migration() {
        let conn = setup_test_db();

        // Verify body_fetched_at column exists
        let col_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM pragma_table_info('emails') WHERE name = 'body_fetched_at'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(col_count, 1, "body_fetched_at column should exist");

        // Verify index exists
        let index_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='index' AND name='idx_emails_body_fetched_at'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            index_count, 1,
            "idx_emails_body_fetched_at index should exist"
        );

        // Insert an email with body content
        conn.execute(
            "INSERT INTO accounts (id, email, display_name, imap_host, imap_port, imap_encryption, smtp_host, smtp_port, smtp_encryption, username)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            rusqlite::params![
                "acc1",
                "test@test.com",
                "Test",
                "imap.test.com",
                993,
                "Tls",
                "smtp.test.com",
                587,
                "Tls",
                "test"
            ],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO folders (id, account_id, name, path, folder_type) VALUES (?1, ?2, ?3, ?4, ?5)",
            rusqlite::params!["f1", "acc1", "INBOX", "INBOX", "inbox"],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO emails (id, account_id, folder_id, uid, message_id, subject, from_address, date, snippet, is_read, is_starred, is_draft, has_attachments, body_text, body_html, raw_size, body_fetched_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17)",
            rusqlite::params![
                "e1",
                "acc1",
                "f1",
                1_i64,
                "<msg@test.com>",
                "Test",
                "sender@test.com",
                "2024-01-01T00:00:00Z",
                "snippet",
                false,
                false,
                false,
                false,
                "Body content",
                Option::<String>::None,
                2048_i64,
                Option::<String>::None
            ],
        )
        .unwrap();

        // Query emails needing body fetch
        let needing_fetch: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM emails WHERE body_fetched_at IS NULL",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(needing_fetch, 1);

        // Update body and set fetched_at
        let now = chrono::Utc::now().format("%Y-%m-%d %H:%M:%S").to_string();
        conn.execute(
            "UPDATE emails SET body_fetched_at = ?1 WHERE id = ?2",
            rusqlite::params![now, "e1"],
        )
        .unwrap();

        let needing_fetch_after: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM emails WHERE body_fetched_at IS NULL",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(needing_fetch_after, 0);
    }

    #[test]
    fn ensure_performance_indexes_installs_and_uses_indexes_on_full_schema() {
        let db_path =
            std::env::temp_dir().join(format!("fx-mail-perf-indexes-{}.db", uuid::Uuid::new_v4()));
        let pool = init_database_pool(&db_path).unwrap();
        let conn = pool.get().unwrap();

        conn.execute(
            "INSERT INTO accounts (id, email, display_name, imap_host, imap_port, imap_encryption, smtp_host, smtp_port, smtp_encryption, username, password)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
            rusqlite::params![
                "acc1",
                "user@example.com",
                "User",
                "imap.example.com",
                993,
                "Tls",
                "smtp.example.com",
                587,
                "StartTls",
                "user@example.com",
                "secret"
            ],
        )
        .unwrap();

        // Seed valid, invalid JSON, dead-lettered, and 'now' timestamp rows.
        conn.execute(
            "INSERT INTO pending_mutations (id, account_id, email_uid, folder_path, mutation_type, created_at, payload_json)
             VALUES ('pm1', 'acc1', 42, 'INBOX', 'mark_read', 'now', '{\"message_key\":\"mid:1\",\"rule_id\":\"r1\",\"rule_revision\":1}')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO pending_mutations (id, account_id, email_uid, folder_path, mutation_type, created_at, payload_json)
             VALUES ('pm2', 'acc1', 43, 'INBOX', 'star', 'now', 'not-valid-json')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO pending_mutations (id, account_id, email_uid, folder_path, mutation_type, created_at, payload_json)
             VALUES ('pm3', 'acc1', 44, 'INBOX', 'delete', 'now', '{\"dead_letter\":true}')",
            [],
        )
        .unwrap();

        conn.execute(
            "INSERT INTO agent_sessions (id, account_id, title, created_at, updated_at)
             VALUES ('s1', 'acc1', 'Session', 'now', 'now')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO agent_messages (id, session_id, role, content, created_at)
             VALUES ('m1', 's1', 'user', 'hello', 'now')",
            [],
        )
        .unwrap();

        let plan_for = |sql: &str| -> String {
            let mut stmt = conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
            let details: Vec<String> = stmt
                .query_map([], |row| row.get::<_, String>(3))
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap();
            details.join(" | ")
        };

        let mail_lookup_plan = plan_for(
            "SELECT EXISTS(SELECT 1 FROM pending_mutations
              WHERE account_id='acc1' AND folder_path='INBOX' AND email_uid=42
                AND calendar_event_id IS NULL
                AND (CASE WHEN payload_json IS NOT NULL AND json_valid(payload_json)
                     THEN COALESCE(json_extract(payload_json, '$.dead_letter'), 0)
                     ELSE 0 END) = 0)",
        );
        assert!(
            mail_lookup_plan.contains("idx_pending_mutations_mail_lookup"),
            "expected idx_pending_mutations_mail_lookup in plan: {mail_lookup_plan}"
        );

        let rule_origin_plan = plan_for(
            "SELECT 1 FROM pending_mutations
              WHERE account_id = 'acc1'
                AND payload_json IS NOT NULL
                AND json_valid(payload_json)
                AND json_extract(payload_json, '$.message_key') = 'mid:1'
                AND json_extract(payload_json, '$.rule_id') = 'r1'
                AND json_extract(payload_json, '$.rule_revision') = 1",
        );
        assert!(
            rule_origin_plan.contains("idx_pending_mutations_rule_origin"),
            "expected idx_pending_mutations_rule_origin in plan: {rule_origin_plan}"
        );

        let agent_msg_plan = plan_for(
            "SELECT id, role, content, created_at FROM agent_messages
              WHERE session_id = 's1' ORDER BY created_at ASC",
        );
        assert!(
            agent_msg_plan.contains("idx_agent_messages_session_created"),
            "expected idx_agent_messages_session_created in plan: {agent_msg_plan}"
        );

        // Verify live vs dead-letter behavior via offline_queue service.
        assert!(crate::services::offline_queue::has_pending_mail_mutation(
            &conn, "acc1", "INBOX", 42
        )
        .unwrap());
        assert!(crate::services::offline_queue::has_pending_mail_mutation(
            &conn, "acc1", "INBOX", 43
        )
        .unwrap());
        assert!(!crate::services::offline_queue::has_pending_mail_mutation(
            &conn, "acc1", "INBOX", 44
        )
        .unwrap());
        drop(conn);
        drop(pool);
        remove_database_files(&db_path);
    }

    #[test]
    fn ensure_performance_indexes_is_safe_on_partial_and_empty_schemas() {
        let empty = Connection::open_in_memory().unwrap();
        ensure_performance_indexes(&empty).unwrap();

        let partial = Connection::open_in_memory().unwrap();
        partial
            .execute_batch(
                "CREATE TABLE pending_mutations (id TEXT PRIMARY KEY, account_id TEXT NOT NULL);
                 CREATE TABLE agent_messages (id TEXT PRIMARY KEY, session_id TEXT NOT NULL);",
            )
            .unwrap();
        ensure_performance_indexes(&partial).unwrap();
    }

    #[test]
    #[ignore = "10WH benchmark"]
    fn bench_10wh_pending_mutations_and_agent_messages_indexes() {
        let db_path =
            std::env::temp_dir().join(format!("fx-mail-bench-indexes-{}.db", uuid::Uuid::new_v4()));
        let conn = init_database(&db_path).unwrap();

        conn.execute(
            "INSERT INTO accounts (id, email, display_name, imap_host, imap_port, imap_encryption, smtp_host, smtp_port, smtp_encryption, username, password)
             VALUES ('acc1', 'bench@example.com', 'Bench', 'imap.example.com', 993, 'Tls', 'smtp.example.com', 587, 'StartTls', 'bench@example.com', 'secret')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO agent_sessions (id, account_id, title, created_at, updated_at)
             VALUES ('s1', 'acc1', 'Bench Session', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
            [],
        )
        .unwrap();

        {
            let tx = conn.unchecked_transaction().unwrap();
            for i in 0..2000_i64 {
                let payload = format!(
                    "{{\"message_key\":\"mid:{i}\",\"rule_id\":\"r1\",\"rule_revision\":1}}"
                );
                tx.execute(
                    "INSERT INTO pending_mutations (id, account_id, email_uid, folder_path, mutation_type, payload_json)
                     VALUES (?1, 'acc1', ?2, 'INBOX', 'mark_read', ?3)",
                    rusqlite::params![format!("pm-{i}"), i + 1, payload],
                )
                .unwrap();
            }
            for i in 0..5000_i64 {
                tx.execute(
                    "INSERT INTO agent_messages (id, session_id, role, content, created_at)
                     VALUES (?1, 's1', 'user', 'msg', ?2)",
                    rusqlite::params![format!("m-{i}"), format!("2026-01-01T00:00:{:05}", i)],
                )
                .unwrap();
            }
            tx.commit().unwrap();
        }

        let t0 = std::time::Instant::now();
        let mut hits = 0usize;
        for uid in 1..=5000_u32 {
            if crate::services::offline_queue::has_pending_mail_mutation(
                &conn, "acc1", "INBOX", uid,
            )
            .unwrap()
            {
                hits += 1;
            }
        }
        let mail_lookup_ms = t0.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(hits, 2000);
        println!(
            "10WH_BENCH pending_mutations_mail_lookup lookups=5000 elapsed_ms={mail_lookup_ms:.3}"
        );

        let t1 = std::time::Instant::now();
        let mut stmt = conn
            .prepare(
                "SELECT id FROM agent_messages WHERE session_id = ?1 ORDER BY created_at ASC LIMIT 50",
            )
            .unwrap();
        for _ in 0..200 {
            let rows: Vec<String> = stmt
                .query_map(["s1"], |r| r.get(0))
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap();
            assert_eq!(rows.len(), 50);
        }
        let agent_msg_ms = t1.elapsed().as_secs_f64() * 1000.0;
        println!(
            "10WH_BENCH agent_messages_session_created queries=200 elapsed_ms={agent_msg_ms:.3}"
        );
        drop(stmt);
        drop(conn);
        remove_database_files(&db_path);
    }
}

#[cfg(test)]
mod w3_email_fts_tests {
    use super::*;

    fn seed_account_and_folder(conn: &Connection) {
        conn.execute("PRAGMA foreign_keys = ON;", []).unwrap();
        migrations::run_migrations(conn).unwrap();
        conn.execute(
            "INSERT INTO accounts (id, email, display_name, imap_host, imap_port, imap_encryption, smtp_host, smtp_port, smtp_encryption, username)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            rusqlite::params![
                "acc1",
                "alice@example.test",
                "Alice",
                "imap.example.test",
                993,
                "Tls",
                "smtp.example.test",
                587,
                "Tls",
                "alice"
            ],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO folders (id, account_id, name, path, folder_type) VALUES ('f1', 'acc1', 'INBOX', 'INBOX', 'inbox')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO folders (id, account_id, name, path, folder_type) VALUES ('f2', 'acc1', 'Archive', 'Archive', 'archive')",
            [],
        )
        .unwrap();
    }

    #[test]
    fn ensure_filtered_emails_au_trigger_is_idempotent_and_syncs_fts() {
        // Legacy/partial DB without emails/emails_fts must be a safe no-op.
        let bare = Connection::open_in_memory().unwrap();
        ensure_filtered_emails_au_trigger(&bare).unwrap();

        let conn = Connection::open_in_memory().unwrap();
        seed_account_and_folder(&conn);
        ensure_filtered_emails_au_trigger(&conn).unwrap();
        ensure_filtered_emails_au_trigger(&conn).unwrap();

        let trigger_sql: String = conn
            .query_row(
                "SELECT sql FROM sqlite_master WHERE type = 'trigger' AND name = 'emails_au'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let lower = trigger_sql.to_ascii_lowercase();
        assert!(
            lower.contains("after update of subject, from_address, from_name, snippet, body_text")
        );
        assert!(lower.contains("when old.subject is not new.subject"));

        conn.execute(
            "INSERT INTO emails (id, account_id, folder_id, uid, message_id, subject, from_address, from_name, date, snippet, is_read, is_starred, is_draft, has_attachments, body_text, raw_size)
             VALUES ('e1', 'acc1', 'f1', 1, '<m1@test>', 'Quarterly Alpha', 'bob@example.test', 'Bob', '2026-12-30 00:00:00', 'Initial snippet', 0, 0, 0, 0, 'Body contains zebra', 100)",
            [],
        )
        .unwrap();

        let matches = |q: &str| -> i64 {
            conn.query_row(
                "SELECT COUNT(*) FROM emails_fts WHERE emails_fts MATCH ?1",
                [q],
                |row| row.get(0),
            )
            .unwrap()
        };
        assert_eq!(matches("zebra"), 1);

        // Non-FTS updates must preserve FTS5 visibility.
        conn.execute(
            "UPDATE emails SET is_read = 1, is_starred = 1, folder_id = 'f2', date = 'now' WHERE id = 'e1'",
            [],
        )
        .unwrap();
        assert_eq!(matches("zebra"), 1);
        assert_eq!(matches("Alpha"), 1);

        // FTS column update (including NULL -> non-NULL) must update FTS5.
        conn.execute(
            "UPDATE emails SET subject = 'Quarterly Beta', body_text = 'Updated giraffe' WHERE id = 'e1'",
            [],
        )
        .unwrap();
        assert_eq!(matches("Alpha"), 0);
        assert_eq!(matches("zebra"), 0);
        assert_eq!(matches("Beta"), 1);
        assert_eq!(matches("giraffe"), 1);
    }

    #[test]
    #[ignore = "10WH benchmark"]
    fn bench_w3_filtered_emails_au_trigger() {
        let conn = Connection::open_in_memory().unwrap();
        seed_account_and_folder(&conn);
        ensure_filtered_emails_au_trigger(&conn).unwrap();
        let body: String = (0..120).map(|i| format!("token_{i} payload ")).collect();
        conn.execute_batch("BEGIN IMMEDIATE;").unwrap();
        for i in 0..1000 {
            conn.execute(
                "INSERT INTO emails (id, account_id, folder_id, uid, message_id, subject, from_address, date, snippet, is_read, is_starred, is_draft, has_attachments, body_text, raw_size)
                 VALUES (?1, 'acc1', 'f1', ?2, ?3, 'Bench Subject', 'sender@example.test', '2026-12-30 00:00:00', 'snip', 0, 0, 0, 0, ?4, 2000)",
                rusqlite::params![format!("b{i}"), i + 1, format!("<b{i}@test>"), body],
            )
            .unwrap();
        }
        conn.execute_batch("COMMIT;").unwrap();
        let start = std::time::Instant::now();
        conn.execute("UPDATE emails SET is_read = 1", []).unwrap();
        let elapsed_ms = start.elapsed().as_secs_f64() * 1000.0;
        println!("10WH_BENCH emails_au_update_is_read rows=1000 elapsed_ms={elapsed_ms:.3}");
    }
}
