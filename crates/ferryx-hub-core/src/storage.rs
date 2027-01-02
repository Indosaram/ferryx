use std::path::{Path, PathBuf};
use std::str::FromStr;

use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
use sqlx::SqlitePool;

pub use crate::error::HUB_UPGRADE_PENDING;
use crate::error::{HubError, Result};

/// How long a connection waits for another writer before "database is locked".
pub const BUSY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// WAL auto-checkpoint threshold in pages (~16 MiB at 4 KiB pages). SQLite's 1000-page (~4 MiB)
/// default triggers frequent checkpoint fsyncs and APFS COW write amplification during bursts.
pub const WAL_AUTOCHECKPOINT_PAGES: u32 = 4000;

/// Soft ceiling in bytes on the WAL file size after a checkpoint (32 MiB) so raising
/// `wal_autocheckpoint` never lets the WAL grow without bound.
pub const JOURNAL_SIZE_LIMIT_BYTES: i64 = 32 * 1024 * 1024;

/// Opens the hub database for anything but the hub itself. A new database gets every embedded
/// migration; one that an earlier build migrated but that the hub has not converted yet is left
/// untouched and refused with [`HubError::UpgradePending`] (contract section 8: the old hub may
/// still be running on it).
///
/// A memory pool uses one connection: each extra connection would be a different
/// in-memory database.
///
/// WAL lets readers run beside the writer, and `BUSY_TIMEOUT` makes a second writer wait
/// instead of failing: with rollback journaling and no timeout, concurrent watchers hit
/// "database is locked" (2026-10-24).
///
/// Opening and migrating run under an exclusive lock on `<path>.open-lock`. Switching a fresh
/// (rollback-journal) file to WAL upgrades a read transaction to a write one, and SQLite never
/// calls the busy handler for that upgrade: two processes opening a new hub database at once
/// failed with code 5 "database is locked" despite `BUSY_TIMEOUT` (2026-10-28, q28: 9 of 10
/// runs on Linux). The lock also keeps two openers from migrating at once.
pub async fn connect(path: &Path) -> Result<SqlitePool> {
    let _open_lock = hold_open_lock(path).await?;
    if upgrade_pending(path).await? {
        return Err(HubError::UpgradePending(format!(
            "{} was not converted by this build's hub",
            path.display()
        )));
    }
    open_and_migrate(path).await
}

/// [`connect`] for the hub process, which alone converts an existing database: first it copies
/// the database as the earlier build left it. Staged imports, new databases and tests may use it
/// too. The daemon's hub start holds [`own`] on the database while its hub lives.
pub async fn connect_for_hub(path: &Path) -> Result<SqlitePool> {
    let _open_lock = hold_open_lock(path).await?;
    open_and_migrate(path).await
}

async fn hold_open_lock(path: &Path) -> Result<std::fs::File> {
    let db_path = path.to_owned();
    crate::running_bot::spawn_blocking(move || {
        let lock = lock_open(&db_path)?;
        crate::staged_swap::finish_interrupted_swap(&db_path)?;
        Ok::<_, std::io::Error>(lock)
    })
    .await
    .map_err(|error| HubError::message(format!("hub database open lock: {error}")))?
    .map_err(HubError::from)
}

async fn open_and_migrate(path: &Path) -> Result<SqlitePool> {
    let uri = format!("sqlite://{}", path.display());
    let options = SqliteConnectOptions::from_str(&uri)
        .map_err(|error| HubError::config(format!("hub database url: {error}")))?
        .create_if_missing(true)
        .foreign_keys(true)
        .journal_mode(sqlx::sqlite::SqliteJournalMode::Wal)
        .synchronous(sqlx::sqlite::SqliteSynchronous::Normal)
        .busy_timeout(BUSY_TIMEOUT)
        .pragma("wal_autocheckpoint", WAL_AUTOCHECKPOINT_PAGES.to_string())
        .pragma("journal_size_limit", JOURNAL_SIZE_LIMIT_BYTES.to_string())
        .pragma("temp_store", "MEMORY");
    let pool = SqlitePoolOptions::new()
        .max_connections(2)
        .connect_with(options)
        .await?;
    backup_before_upgrades(&pool, path).await?;
    migrate(&pool).await?;
    Ok(pool)
}

/// The migration that converts work state to one phase plus typed blocks.
const WORK_CORE_MIGRATION: i64 = 980;

/// Whether an earlier build migrated the database at `path` and it still has to be converted.
/// Writes nothing. A missing or new database has nothing to convert.
pub async fn upgrade_pending(path: &Path) -> Result<bool> {
    if !tokio::fs::try_exists(path).await? {
        return Ok(false);
    }
    let pool = connect_existing(path).await?;
    let pending = async {
        Ok::<_, HubError>(
            has_migration_table(&pool).await?
                && sqlx::query_scalar(
                    "SELECT EXISTS(SELECT 1 FROM _sqlx_migrations)
                        AND NOT EXISTS(SELECT 1 FROM _sqlx_migrations WHERE version = ?)",
                )
                .bind(WORK_CORE_MIGRATION)
                .fetch_one(&pool)
                .await?,
        )
    }
    .await;
    close_fully(&pool).await;
    pending
}

async fn has_migration_table(pool: &SqlitePool) -> Result<bool> {
    Ok(sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = '_sqlx_migrations')",
    )
    .fetch_one(pool)
    .await?)
}

/// The databases this process's hub owns, each with its held `<path>.owner` lock.
static OWNED: std::sync::Mutex<Vec<(PathBuf, std::fs::File)>> = std::sync::Mutex::new(Vec::new());

/// Takes the exclusive lock on `<db_path>.owner` for this process's hub and keeps it until
/// [`disown`]; a database this process already owns stays owned. Refused while another process
/// holds it. Blocking.
pub fn own(db_path: &Path) -> Result<()> {
    let mut owned = OWNED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if owned.iter().any(|(path, _)| path == db_path) {
        return Ok(());
    }
    let file = lock_file(db_path, ".owner")?;
    match file.try_lock() {
        Ok(()) => {
            owned.push((db_path.to_owned(), file));
            Ok(())
        }
        Err(std::fs::TryLockError::WouldBlock) => Err(HubError::UpgradePending(format!(
            "another hub still owns {}",
            db_path.display()
        ))),
        Err(std::fs::TryLockError::Error(error)) => Err(error.into()),
    }
}

/// Ends this process's ownership of every database: its hub stopped, parked or handed over.
pub fn disown() {
    OWNED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clear();
}

fn lock_file(db_path: &Path, suffix: &str) -> std::io::Result<std::fs::File> {
    std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(suffixed(db_path, suffix))
}

/// The first migration of the supervisor's pane sessions (plan todo 22).
const PANE_SESSIONS_MIGRATION: i64 = 961;
/// Suffix of the copy of a hub database taken before the pane-session migrations ran on it.
pub const PANE_SESSIONS_BACKUP_SUFFIX: &str = ".before-pane-sessions";
/// Suffix of the copy of a hub database taken before the work-core conversion ran on it.
pub const WORK_CORE_BACKUP_SUFFIX: &str = ".before-work-core";
/// The migrations a database is copied before, each with its copy's suffix.
const BACKUPS: [(i64, &str); 2] = [
    (PANE_SESSIONS_MIGRATION, PANE_SESSIONS_BACKUP_SUFFIX),
    (WORK_CORE_MIGRATION, WORK_CORE_BACKUP_SUFFIX),
];

/// The copy [`connect_for_hub`] takes of `db_path` before the pane-session migrations ran on it.
pub fn pane_sessions_backup(db_path: &Path) -> PathBuf {
    suffixed(db_path, PANE_SESSIONS_BACKUP_SUFFIX)
}

/// The copy [`connect_for_hub`] takes of `db_path` before the work-core conversion ran on it.
pub fn work_core_backup(db_path: &Path) -> PathBuf {
    suffixed(db_path, WORK_CORE_BACKUP_SUFFIX)
}

fn suffixed(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}

/// Copies a database that ran migrations before but not yet one of [`BACKUPS`], before it runs:
/// the database exactly as the earlier build left it. A new database has nothing to keep.
/// The upgrade that follows may only run beside a copy that can be read back.
async fn check_copy(copy: &Path) -> Result<()> {
    let pool = connect_readonly(copy).await?;
    let verdict: std::result::Result<String, sqlx::Error> =
        sqlx::query_scalar("PRAGMA integrity_check")
            .fetch_one(&pool)
            .await;
    close_fully(&pool).await;
    match verdict?.as_str() {
        "ok" => Ok(()),
        problem => Err(HubError::message(format!(
            "database copy {} is damaged: {problem}",
            copy.display()
        ))),
    }
}

/// Makes the rename of the copy durable.
async fn sync_parent(path: &Path) -> Result<()> {
    #[cfg(unix)]
    if let Some(parent) = path.parent() {
        let parent = parent.to_owned();
        crate::running_bot::spawn_blocking(move || std::fs::File::open(parent)?.sync_all())
            .await
            .map_err(|error| HubError::message(format!("database folder sync: {error}")))??;
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

async fn backup_before_upgrades(pool: &SqlitePool, path: &Path) -> Result<()> {
    if !has_migration_table(pool).await? {
        return Ok(());
    }
    for (migration, suffix) in BACKUPS {
        let upgraded: bool =
            sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM _sqlx_migrations WHERE version = ?)")
                .bind(migration)
                .fetch_one(pool)
                .await?;
        if !upgraded {
            backup_once(pool, &suffixed(path, suffix)).await?;
        }
    }
    Ok(())
}

/// Writes a copy of the database of `pool` to `target` unless one is there: a copy from an earlier
/// start that stopped before it finished upgrading is older and kept. The copy is written under
/// another name and renamed, so `target` is always a whole database.
pub async fn backup_once(pool: &SqlitePool, target: &Path) -> Result<()> {
    if tokio::fs::try_exists(target).await? {
        return check_copy(target).await;
    }
    let partial = suffixed(target, ".partial");
    // What a start cut off while copying left; never a finished copy.
    match tokio::fs::remove_file(&partial).await {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    sqlx::query("VACUUM INTO ?")
        .bind(partial.to_string_lossy().into_owned())
        .execute(pool)
        .await?;
    // VACUUM INTO does not flush its file; the upgrade that follows must not outlive the copy.
    let written = partial.clone();
    crate::running_bot::spawn_blocking(move || {
        std::fs::OpenOptions::new()
            .write(true)
            .open(written)?
            .sync_all()
    })
    .await
    .map_err(|error| HubError::message(format!("database copy sync: {error}")))??;
    // Checked before it takes its name: a damaged copy is written again by the next start.
    check_copy(&partial).await?;
    tokio::fs::rename(&partial, target).await?;
    sync_parent(target).await?;
    Ok(())
}

/// Takes the exclusive `<db_path>.open-lock` that [`connect`] and [`connect_for_hub`] hold while they open and
/// migrate; released when the returned file drops. Blocking.
pub fn lock_open(db_path: &Path) -> std::io::Result<std::fs::File> {
    let file = lock_file(db_path, ".open-lock")?;
    file.lock()?;
    Ok(file)
}

/// Closes `pool` and returns once every one of its SQLite connections is closed, so another
/// connection may change the file's journal mode or rename it right after (the staged-database
/// seal and swap). sqlx 0.8's `Pool::close` can return early: a connection whose release was
/// in flight lands in the idle queue after the last pop, and closing an idle connection hands
/// back a permit it no longer held, so on a multi-connection pool the permit wait can finish
/// while connections are still open. Each further close pops the idle queue again; the pool's
/// size counts open connections, so close until it is zero (bounded: a connection that never
/// comes back is logged, not waited for forever).
pub async fn close_fully(pool: &SqlitePool) {
    for _ in 0..CLOSE_ROUNDS {
        pool.close().await;
        if pool.size() == 0 {
            return;
        }
        tokio::time::sleep(CLOSE_ROUND_PAUSE).await;
    }
    tracing::warn!(
        open = pool.size(),
        "hub database pool still has open connections after close"
    );
}

const CLOSE_ROUNDS: usize = 200;
const CLOSE_ROUND_PAUSE: std::time::Duration = std::time::Duration::from_millis(10);

/// Folds the WAL of the closed database `path` into its main file, switches it to a rollback
/// journal and syncs it, so that one file carries every committed row wherever it is renamed to.
pub async fn seal(path: &Path) -> Result<()> {
    let pool = connect_existing(path).await?;
    let sealed = fold_wal(&pool).await;
    close_fully(&pool).await;
    sealed?;
    let path = path.to_owned();
    crate::running_bot::spawn_blocking(move || {
        std::fs::OpenOptions::new()
            .write(true)
            .open(path)?
            .sync_all()
    })
    .await
    .map_err(|error| crate::error::HubError::message(format!("database sync: {error}")))??;
    Ok(())
}

async fn fold_wal(pool: &SqlitePool) -> Result<()> {
    let (busy, _, _): (i64, i64, i64) = sqlx::query_as("PRAGMA wal_checkpoint(TRUNCATE)")
        .fetch_one(pool)
        .await?;
    if busy != 0 {
        return Err(crate::error::HubError::message("its WAL is still in use"));
    }
    let mode: String = sqlx::query_scalar("PRAGMA journal_mode = DELETE")
        .fetch_one(pool)
        .await?;
    if !mode.eq_ignore_ascii_case("delete") {
        let why = format!("journal mode stayed {mode}");
        return Err(crate::error::HubError::message(why));
    }
    Ok(())
}

/// Opens an existing hub database on one connection without creating it or applying
/// migrations: a short read (or flag write) by a daemon whose hub is not open. Fails when the
/// file does not exist.
pub async fn connect_existing(path: &Path) -> Result<SqlitePool> {
    let uri = format!("sqlite://{}", path.display());
    let options = SqliteConnectOptions::from_str(&uri)
        .map_err(|error| crate::error::HubError::config(format!("hub database url: {error}")))?
        .busy_timeout(BUSY_TIMEOUT);
    SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(options)
        .await
        .map_err(crate::error::HubError::from)
}

/// Opens an existing database without applying migrations. Import uses this so a
/// live omo-gateway file is never rewritten by the hub's own schema.
pub async fn connect_readonly(path: &Path) -> Result<SqlitePool> {
    let uri = format!("sqlite://{}", path.display());
    let options = SqliteConnectOptions::from_str(&uri)
        .map_err(|error| crate::error::HubError::config(format!("hub database url: {error}")))?
        .read_only(true)
        .foreign_keys(false);
    SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(options)
        .await
        .map_err(crate::error::HubError::from)
}

pub async fn memory() -> Result<SqlitePool> {
    memory_from_template("hub", migrator()).await
}

/// Opens a fresh isolated in-memory SQLite pool pre-populated with all embedded migrations of
/// `migrator` via a content-addressed template file (`VACUUM INTO` + lock-free `immutable=1`
/// `sqlite3_backup`). Every process (including parallel `cargo-nextest` child processes) reuses
/// the same template file instead of replaying DDL migrations from scratch on every test.
/// Falls back transparently to running `migrator` directly if template setup or backup fails.
pub async fn memory_from_template(
    tag: &str,
    migrator: &'static sqlx::migrate::Migrator,
) -> Result<SqlitePool> {
    let options = SqliteConnectOptions::from_str("sqlite::memory:")
        .map_err(|error| crate::error::HubError::config(error.to_string()))?
        .foreign_keys(true);
    // The database lives only as long as its one connection, so that connection is never
    // retired for idling or age (a long dry-run import would otherwise lose its tables).
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .min_connections(1)
        .idle_timeout(None)
        .max_lifetime(None)
        .connect_with(options)
        .await?;

    match ensure_template_file(tag, migrator).await {
        Ok(template_path) => {
            let mut conn = pool.acquire().await?;
            let restore_result = {
                let mut handle = conn.lock_handle().await?;
                restore_from_template(handle.as_raw_handle().as_ptr(), &template_path)
            };
            match restore_result {
                Ok(()) => {
                    sqlx::query("PRAGMA foreign_keys = ON")
                        .execute(&mut *conn)
                        .await?;
                    drop(conn);
                    return Ok(pool);
                }
                Err(error) => {
                    drop(conn);
                    tracing::warn!(%error, tag, "sqlite template restore failed; falling back to direct migrate");
                }
            }
        }
        Err(error) => {
            tracing::warn!(%error, tag, "sqlite template build failed; falling back to direct migrate");
        }
    }

    // Fail-open fallback: open a pristine `:memory:` pool and run migrations normally.
    pool.close().await;
    let fallback_options = SqliteConnectOptions::from_str("sqlite::memory:")
        .map_err(|error| crate::error::HubError::config(error.to_string()))?
        .foreign_keys(true);
    let fallback_pool = SqlitePoolOptions::new()
        .max_connections(1)
        .min_connections(1)
        .idle_timeout(None)
        .max_lifetime(None)
        .connect_with(fallback_options)
        .await?;
    migrator.run(&fallback_pool).await?;
    Ok(fallback_pool)
}

fn template_cache_dir() -> std::path::PathBuf {
    #[cfg(target_os = "linux")]
    {
        let shm = Path::new("/dev/shm");
        if shm.is_dir() {
            let dir = shm.join("ferryx-sqlite-templates");
            if std::fs::create_dir_all(&dir).is_ok() {
                return dir;
            }
        }
    }
    let dir = std::env::temp_dir().join("ferryx-sqlite-templates");
    let _ = std::fs::create_dir_all(&dir);
    dir
}

fn migrator_fingerprint(tag: &str, migrator: &sqlx::migrate::Migrator) -> String {
    use sha2::{Digest, Sha256};

    let mut hasher = Sha256::new();
    hasher.update(b"ferryx-sqlite-tpl-v1:");
    hasher.update(tag.as_bytes());
    hasher.update(b":");
    for migration in migrator.iter() {
        hasher.update(migration.version.to_le_bytes());
        hasher.update([migration.migration_type.is_down_migration() as u8]);
        hasher.update(migration.checksum.as_ref());
    }
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(24);
    for byte in &digest[..12] {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    hex
}

async fn ensure_template_file(
    tag: &str,
    migrator: &'static sqlx::migrate::Migrator,
) -> std::result::Result<std::path::PathBuf, String> {
    use std::collections::HashMap;
    use std::sync::{Mutex, OnceLock};

    static PATHS: OnceLock<Mutex<HashMap<String, std::path::PathBuf>>> = OnceLock::new();
    let key = format!("{tag}-{}", migrator_fingerprint(tag, migrator));
    if let Some(existing) = PATHS
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&key)
        .cloned()
    {
        if existing.is_file() {
            return Ok(existing);
        }
    }

    let base_dir = template_cache_dir();
    let template_path = base_dir.join(format!("tpl-{key}.sqlite"));
    if template_path.is_file() {
        PATHS
            .get_or_init(Default::default)
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(key, template_path.clone());
        return Ok(template_path);
    }

    let staging = base_dir.join(format!(
        ".staging-{}-{}",
        std::process::id(),
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&staging)
        .map_err(|error| format!("create staging dir {}: {error}", staging.display()))?;
    let build_db = staging.join("build.sqlite");
    let vacuumed_db = staging.join("vacuumed.sqlite");

    let build_result: std::result::Result<(), String> = async {
        let options = SqliteConnectOptions::new()
            .filename(&build_db)
            .create_if_missing(true)
            .foreign_keys(true)
            .journal_mode(sqlx::sqlite::SqliteJournalMode::Delete)
            .synchronous(sqlx::sqlite::SqliteSynchronous::Off);
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(options)
            .await
            .map_err(|error| format!("open build db: {error}"))?;
        migrator
            .run(&pool)
            .await
            .map_err(|error| format!("migrate template db: {error}"))?;
        sqlx::query("VACUUM INTO ?")
            .bind(vacuumed_db.to_string_lossy().as_ref())
            .execute(&pool)
            .await
            .map_err(|error| format!("vacuum template db: {error}"))?;
        close_fully(&pool).await;
        Ok(())
    }
    .await;

    if let Err(error) = build_result {
        let _ = std::fs::remove_dir_all(&staging);
        return Err(error);
    }

    // Atomic rename into place; if a concurrent process won the race and already installed the
    // identical content-addressed file, reuse its file cleanly.
    if let Err(error) = std::fs::rename(&vacuumed_db, &template_path) {
        if !template_path.is_file() {
            let _ = std::fs::remove_dir_all(&staging);
            return Err(format!(
                "install template {}: {error}",
                template_path.display()
            ));
        }
    }
    let _ = std::fs::remove_dir_all(&staging);

    PATHS
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(key, template_path.clone());
    Ok(template_path)
}

fn sqlite_immutable_uri(path: &Path) -> String {
    let raw = path.to_string_lossy().replace('\\', "/");
    let mut encoded = String::with_capacity(raw.len() + 24);
    encoded.push_str("file:");
    if !raw.starts_with('/') {
        encoded.push('/');
    }
    for ch in raw.chars() {
        match ch {
            '%' => encoded.push_str("%25"),
            '?' => encoded.push_str("%3F"),
            '#' => encoded.push_str("%23"),
            _ => encoded.push(ch),
        }
    }
    encoded.push_str("?immutable=1");
    encoded
}

fn restore_from_template(
    dst: *mut libsqlite3_sys::sqlite3,
    template: &Path,
) -> std::result::Result<(), String> {
    let uri = std::ffi::CString::new(sqlite_immutable_uri(template))
        .map_err(|error| format!("invalid template URI: {error}"))?;
    let mut src: *mut libsqlite3_sys::sqlite3 = std::ptr::null_mut();
    let flags = libsqlite3_sys::SQLITE_OPEN_READONLY
        | libsqlite3_sys::SQLITE_OPEN_URI
        | libsqlite3_sys::SQLITE_OPEN_NOMUTEX;
    // SAFETY: `uri` is NUL-terminated; `src` receives a freshly opened read-only connection
    // that is closed unconditionally before returning.
    let open_rc =
        unsafe { libsqlite3_sys::sqlite3_open_v2(uri.as_ptr(), &mut src, flags, std::ptr::null()) };
    if open_rc != libsqlite3_sys::SQLITE_OK || src.is_null() {
        if !src.is_null() {
            // SAFETY: `src` was initialized by `sqlite3_open_v2`.
            unsafe {
                libsqlite3_sys::sqlite3_close(src);
            }
        }
        return Err(format!("sqlite3_open_v2 failed with rc={open_rc}"));
    }
    // SAFETY: `dst` is uniquely locked via `LockedSqliteHandle`, `src` is a private read-only
    // handle opened above, and both database names are static NUL-terminated C strings.
    let result = unsafe {
        let backup =
            libsqlite3_sys::sqlite3_backup_init(dst, c"main".as_ptr(), src, c"main".as_ptr());
        if backup.is_null() {
            Err("sqlite3_backup_init returned null".to_owned())
        } else {
            let step_rc = libsqlite3_sys::sqlite3_backup_step(backup, -1);
            let finish_rc = libsqlite3_sys::sqlite3_backup_finish(backup);
            if step_rc == libsqlite3_sys::SQLITE_DONE && finish_rc == libsqlite3_sys::SQLITE_OK {
                Ok(())
            } else {
                Err(format!(
                    "sqlite3_backup failed: step={step_rc} finish={finish_rc}"
                ))
            }
        }
    };
    // SAFETY: `src` is no longer referenced after `sqlite3_backup_finish`.
    unsafe {
        libsqlite3_sys::sqlite3_close(src);
    }
    result
}

static MIGRATOR: sqlx::migrate::Migrator = sqlx::migrate!("./migrations");

/// Embedded hub SQLite migrations compiled once in `ferryx-hub-core`.
pub fn migrator() -> &'static sqlx::migrate::Migrator {
    &MIGRATOR
}

/// The newest schema version this build can read.
pub fn latest_schema_version() -> i64 {
    migrator().iter().map(|one| one.version).max().unwrap_or(0)
}

pub async fn migrate(pool: &SqlitePool) -> Result<()> {
    let migrator = migrator();
    // sqlx's SQLite migrator takes no lock (its `lock()` is a no-op): two processes opening a
    // fresh or older hub database at once (the daemon's hub start and a `ferryx-cli supervisor`
    // command) both read the applied list, and the one that loses the write lock then re-runs
    // a migration the other committed ("duplicate column name", a duplicate version row) and
    // the hub does not open. A failed run is retried while the applied count still grows (the
    // winner's commits, or this run's own progress); a failure with no progress is a real one.
    // Bounded: the count cannot exceed the number of migrations.
    reconcile_line_ending_checksums(pool, migrator).await?;
    let mut applied = applied_migrations(pool).await;
    loop {
        match migrator.run(pool).await {
            Ok(()) => return Ok(()),
            Err(error) => {
                let now = applied_migrations(pool).await;
                if now <= applied {
                    return Err(error.into());
                }
                tracing::info!(%error, applied = now, "another process migrated the hub database concurrently; migrating again");
                applied = now;
            }
        }
    }
}

/// Rows in sqlx's migration table; 0 before the first migration created it.
async fn applied_migrations(pool: &SqlitePool) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM _sqlx_migrations")
        .fetch_one(pool)
        .await
        .unwrap_or(0)
}

/// sqlx stores the SHA-384 of each migration's SQL text as the binary embedded it. A checkout
/// with `core.autocrlf=true` (Windows) embeds CRLF text, so a hub database created by an LF build
/// failed to open there with "migration 1 was previously applied but has been modified", and
/// vice versa; a supervisor checkpoint moved between OSes could not be opened (2026-11-02).
/// A stored checksum that equals the SQL with its line endings normalized to LF or to CRLF is
/// rewritten to the embedded one; any other mismatch is left for sqlx to report.
async fn reconcile_line_ending_checksums(
    pool: &SqlitePool,
    migrator: &sqlx::migrate::Migrator,
) -> Result<()> {
    use sha2::{Digest, Sha384};

    let has_table: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = '_sqlx_migrations'",
    )
    .fetch_one(pool)
    .await?;
    if has_table == 0 {
        return Ok(());
    }
    for migration in migrator.iter() {
        if migration.migration_type.is_down_migration() {
            continue;
        }
        let stored: Option<Vec<u8>> =
            sqlx::query_scalar("SELECT checksum FROM _sqlx_migrations WHERE version = ?")
                .bind(migration.version)
                .fetch_optional(pool)
                .await?;
        let Some(stored) = stored else { continue };
        if stored.as_slice() == migration.checksum.as_ref() {
            continue;
        }
        let lf = migration.sql.replace("\r\n", "\n");
        let crlf = lf.replace('\n', "\r\n");
        let matches_variant = [lf, crlf]
            .iter()
            .any(|text| Sha384::digest(text.as_bytes()).as_slice() == stored.as_slice());
        if !matches_variant {
            continue;
        }
        sqlx::query("UPDATE _sqlx_migrations SET checksum = ? WHERE version = ?")
            .bind(migration.checksum.as_ref())
            .bind(migration.version)
            .execute(pool)
            .await?;
        tracing::info!(
            version = migration.version,
            "hub migration checksum differed only by line endings; rewrote it to this build's"
        );
    }
    Ok(())
}

/// Every hub transaction writes, and most read first (next sequence number, existing row).
/// A deferred `BEGIN` takes its read snapshot first and fails with SQLITE_BUSY_SNAPSHOT
/// (code 517, "database is locked") when another connection commits before its first write;
/// `busy_timeout` never retries that. `BEGIN IMMEDIATE` takes the write lock up front, so a
/// second writer waits on `BUSY_TIMEOUT` instead (2026-10-27: Slack transcript rows and the
/// owner-inbox reconciliation were dropped this way).
#[allow(async_fn_in_trait)]
pub trait WriteTx {
    async fn begin_write(&self) -> sqlx::Result<sqlx::Transaction<'static, sqlx::Sqlite>>;
}

impl WriteTx for SqlitePool {
    async fn begin_write(&self) -> sqlx::Result<sqlx::Transaction<'static, sqlx::Sqlite>> {
        self.begin_with("BEGIN IMMEDIATE").await
    }
}

pub fn now_rfc3339() -> String {
    chrono::Utc::now().to_rfc3339()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn memory_pools_are_isolated_have_foreign_keys_and_all_migrations() {
        let a = memory().await.unwrap();
        let b = memory().await.unwrap();
        let fk_a: i64 = sqlx::query_scalar("PRAGMA foreign_keys")
            .fetch_one(&a)
            .await
            .unwrap();
        assert_eq!(fk_a, 1, "foreign_keys enabled on template-backed pool");
        let applied_a = applied_migrations(&a).await;
        let expected = migrator()
            .iter()
            .filter(|m| !m.migration_type.is_down_migration())
            .count() as i64;
        assert_eq!(applied_a, expected);
        sqlx::query("INSERT INTO hub_meta(key, value) VALUES('tpl_iso', 'only_a')")
            .execute(&a)
            .await
            .unwrap();
        let in_b: Option<String> =
            sqlx::query_scalar("SELECT value FROM hub_meta WHERE key = 'tpl_iso'")
                .fetch_optional(&b)
                .await
                .unwrap();
        assert_eq!(in_b, None, "template-backed pools must be isolated");
        a.close().await;
        b.close().await;
    }

    /// sqlx keys applied migrations by version: two files sharing a version (a merge of two
    /// branches that both took the next number) break every database that opens.
    #[test]
    fn embedded_migration_versions_are_unique() {
        let mut seen = std::collections::HashSet::new();
        for migration in migrator().iter() {
            assert!(
                seen.insert(migration.version),
                "duplicate migration version {}",
                migration.version
            );
        }
    }

    fn sha384(text: &str) -> Vec<u8> {
        use sha2::{Digest, Sha384};
        Sha384::digest(text.as_bytes()).to_vec()
    }

    async fn stored_checksum(pool: &SqlitePool, version: i64) -> Vec<u8> {
        sqlx::query_scalar("SELECT checksum FROM _sqlx_migrations WHERE version = ?")
            .bind(version)
            .fetch_one(pool)
            .await
            .unwrap()
    }

    async fn set_checksum(pool: &SqlitePool, version: i64, checksum: &[u8]) {
        sqlx::query("UPDATE _sqlx_migrations SET checksum = ? WHERE version = ?")
            .bind(checksum)
            .bind(version)
            .execute(pool)
            .await
            .unwrap();
    }

    /// A hub database created by a build whose migrations had the other line endings (LF on
    /// Linux/macOS, CRLF on a Windows `core.autocrlf` checkout) still opens. Both stored
    /// variants are tried, skipping the one equal to the embedded text, so every host covers
    /// the rewrite.
    #[tokio::test]
    async fn a_checksum_differing_only_by_line_endings_is_reconciled() {
        let migrator = migrator();
        let first = migrator.iter().find(|m| m.version == 1).unwrap();
        let lf = first.sql.replace("\r\n", "\n");
        let crlf = lf.replace('\n', "\r\n");
        let mut rewritten = 0;
        for (name, text) in [("LF", lf), ("CRLF", crlf)] {
            let checksum = sha384(&text);
            if checksum.as_slice() == first.checksum.as_ref() {
                continue;
            }
            let pool = memory().await.unwrap();
            set_checksum(&pool, 1, &checksum).await;

            migrate(&pool)
                .await
                .unwrap_or_else(|error| panic!("{name} checksum is reconciled: {error:?}"));
            assert_eq!(
                stored_checksum(&pool, 1).await.as_slice(),
                first.checksum.as_ref(),
                "{name}"
            );
            pool.close().await;
            rewritten += 1;
        }
        assert!(
            rewritten >= 1,
            "at least one line-ending variant differs from the embedded text"
        );
    }

    /// A checksum of genuinely different SQL is still reported as a modified migration.
    #[tokio::test]
    async fn a_checksum_of_modified_sql_still_fails_migration() {
        let pool = memory().await.unwrap();
        let migrator = migrator();
        let first = migrator.iter().find(|m| m.version == 1).unwrap();
        let modified = sha384(&format!("{}\n-- modified\n", first.sql));
        set_checksum(&pool, 1, &modified).await;

        migrate(&pool)
            .await
            .expect_err("a modified migration is still detected");
        assert_eq!(stored_checksum(&pool, 1).await, modified);
        pool.close().await;
    }

    /// Several processes may open a fresh hub database at once (the daemon's hub start beside
    /// a `ferryx-cli supervisor` command, 2026-10-28 q24): every opener gets the full schema.
    #[tokio::test]
    async fn concurrent_openers_of_a_fresh_database_all_migrate_it() {
        let dir = std::env::temp_dir().join(format!("ferryx-hub-race-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("hub.sqlite");
        let (a, b, c, d) = tokio::join!(
            connect(&path),
            connect(&path),
            connect(&path),
            connect(&path)
        );
        for pool in [a, b, c, d] {
            let pool = pool.expect("every concurrent opener migrates");
            let held: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM pragma_table_info('supervisor_goals') WHERE name = 'phase'",
            )
            .fetch_one(&pool)
            .await
            .unwrap();
            assert_eq!(held, 1);
            pool.close().await;
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The q28 failure needed real parallelism: eight openers on worker threads, several fresh
    /// databases in a row, every one of them must open with the full schema.
    #[tokio::test(flavor = "multi_thread", worker_threads = 8)]
    async fn many_parallel_openers_of_fresh_databases_all_open_them() {
        let dir = std::env::temp_dir().join(format!("ferryx-hub-race8-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        for round in 0..6 {
            let path = dir.join(format!("hub-{round}.sqlite"));
            let openers: Vec<_> = (0..8)
                .map(|_| {
                    let path = path.clone();
                    tokio::spawn(async move { connect(&path).await })
                })
                .collect();
            for opener in openers {
                let pool = opener.await.unwrap().unwrap_or_else(|error| {
                    panic!("round {round}: every parallel opener opens: {error:?}")
                });
                let held: i64 = sqlx::query_scalar(
                    "SELECT COUNT(*) FROM pragma_table_info('supervisor_goals') WHERE name = 'phase'",
                )
                .fetch_one(&pool)
                .await
                .unwrap();
                assert_eq!(held, 1, "round {round}");
                pool.close().await;
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_file_database_uses_wal_and_waits_for_a_busy_writer() {
        let dir = std::env::temp_dir().join(format!("ferryx-hub-wal-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let pool = connect(&dir.join("hub.sqlite")).await.unwrap();
        let mode: String = sqlx::query_scalar("PRAGMA journal_mode")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(mode, "wal");
        let timeout: i64 = sqlx::query_scalar("PRAGMA busy_timeout")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(timeout, BUSY_TIMEOUT.as_millis() as i64);
        let autocheckpoint: i64 = sqlx::query_scalar("PRAGMA wal_autocheckpoint")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(autocheckpoint, i64::from(WAL_AUTOCHECKPOINT_PAGES));
        let journal_limit: i64 = sqlx::query_scalar("PRAGMA journal_size_limit")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(journal_limit, JOURNAL_SIZE_LIMIT_BYTES);
        let temp_store: i64 = sqlx::query_scalar("PRAGMA temp_store")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(temp_store, 2, "temp_store=MEMORY");
        pool.close().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A read-then-write transaction must not fail when another connection commits between
    /// its read and its write: with a deferred BEGIN this returned code 517 in production.
    #[tokio::test]
    async fn a_write_transaction_survives_a_commit_between_its_read_and_its_write() {
        let dir = std::env::temp_dir().join(format!("ferryx-hub-snapshot-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let pool = connect(&dir.join("hub.sqlite")).await.unwrap();
        sqlx::query("CREATE TABLE t (n INTEGER)")
            .execute(&pool)
            .await
            .unwrap();

        let mut deferred = pool.begin().await.unwrap();
        let _: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM t")
            .fetch_one(&mut *deferred)
            .await
            .unwrap();
        sqlx::query("INSERT INTO t VALUES (1)")
            .execute(&pool)
            .await
            .unwrap();
        let stale = sqlx::query("INSERT INTO t VALUES (2)")
            .execute(&mut *deferred)
            .await
            .unwrap_err();
        assert!(stale.to_string().contains("517"), "{stale}");
        drop(deferred);

        let mut tx = pool.begin_write().await.unwrap();
        let before: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM t")
            .fetch_one(&mut *tx)
            .await
            .unwrap();
        let other = tokio::spawn({
            let pool = pool.clone();
            async move { sqlx::query("INSERT INTO t VALUES (3)").execute(&pool).await }
        });
        sqlx::query("INSERT INTO t VALUES (4)")
            .execute(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();
        other.await.unwrap().unwrap();
        let after: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM t")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(after, before + 2);
        pool.close().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// After `close_fully` no connection of a busy multi-connection pool keeps the file open:
    /// leaving WAL mode, which needs every other connection gone, succeeds right after.
    #[tokio::test]
    async fn close_fully_leaves_no_connection_open_on_a_busy_pool() {
        let dir = std::env::temp_dir().join(format!("ferryx-hub-close-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let database = dir.join("hub.sqlite");
        for round in 0..20 {
            let pool = connect(&database).await.unwrap();
            let queries: Vec<_> = (0..8)
                .map(|_| {
                    let pool = pool.clone();
                    tokio::spawn(async move {
                        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM sqlite_master")
                            .fetch_one(&pool)
                            .await
                    })
                })
                .collect();
            close_fully(&pool).await;
            assert_eq!(pool.size(), 0, "round {round}: every connection is closed");
            for query in queries {
                let _ = query.await.unwrap();
            }
            let mut conn = <sqlx::SqliteConnection as sqlx::Connection>::connect_with(
                &SqliteConnectOptions::new().filename(&database),
            )
            .await
            .unwrap();
            let mode: String = sqlx::query_scalar("PRAGMA journal_mode=DELETE")
                .fetch_one(&mut conn)
                .await
                .unwrap();
            assert_eq!(mode.to_ascii_lowercase(), "delete", "round {round}");
            let back: String = sqlx::query_scalar("PRAGMA journal_mode=WAL")
                .fetch_one(&mut conn)
                .await
                .unwrap();
            assert_eq!(back.to_ascii_lowercase(), "wal", "round {round}");
            sqlx::Connection::close(conn).await.unwrap();
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn an_upgrade_drops_the_shipped_runtime_marker_and_keeps_the_owner_s_program() {
        let pool = memory().await.unwrap();
        for (stored, kept) in [
            (
                r#"{"omo-compatible":"@bundled","omp":"/opt/omp"}"#,
                r#"{"omp":"/opt/omp"}"#,
            ),
            (
                r#"{"omo-compatible":"/opt/omo"}"#,
                r#"{"omo-compatible":"/opt/omo"}"#,
            ),
        ] {
            sqlx::raw_sql(
                "DELETE FROM hub_meta;
                 INSERT INTO hub_meta(key, value) VALUES('supervisor_mhc_install_failed', 'x')",
            )
            .execute(&pool)
            .await
            .unwrap();
            sqlx::query("INSERT INTO hub_meta(key, value) VALUES('supervisor_harness_bins', ?)")
                .bind(stored)
                .execute(&pool)
                .await
                .unwrap();
            sqlx::raw_sql(include_str!(
                "../migrations/0959_no_bundled_agent_runtime.sql"
            ))
            .execute(&pool)
            .await
            .unwrap();
            let rows: Vec<(String, String)> = sqlx::query_as("SELECT key, value FROM hub_meta")
                .fetch_all(&pool)
                .await
                .unwrap();
            assert_eq!(
                rows,
                [("supervisor_harness_bins".to_owned(), kept.to_owned())]
            );
        }
    }

    /// A source row its schema forbids: `VACUUM INTO` copies it, so the copy is damaged too.
    #[tokio::test]
    async fn a_damaged_copy_never_takes_its_name_and_is_written_again() {
        let dir = std::env::temp_dir().join(format!("ferryx-copy-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let pool = connect_for_hub(&dir.join("hub.sqlite")).await.unwrap();
        let mut conn = pool.acquire().await.unwrap();
        for sql in [
            "CREATE TABLE checked(n INTEGER)",
            "INSERT INTO checked VALUES(NULL)",
            "PRAGMA writable_schema = ON",
            "UPDATE sqlite_master SET sql = 'CREATE TABLE checked(n INTEGER NOT NULL)' WHERE name = 'checked'",
            "PRAGMA writable_schema = RESET",
        ] {
            sqlx::query(sql).execute(&mut *conn).await.unwrap();
        }
        drop(conn);
        let target = dir.join("copy.sqlite");

        let damaged = backup_once(&pool, &target).await;

        assert!(damaged.is_err(), "{damaged:?}");
        assert!(!target.exists(), "a damaged copy took the backup's name");
        sqlx::query("DELETE FROM checked")
            .execute(&pool)
            .await
            .unwrap();
        backup_once(&pool, &target).await.unwrap();
        assert!(target.exists());
        close_fully(&pool).await;
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
