//! Which machine runs a scheduled job.
//!
//! Every `scheduled_jobs` row names the machine that runs it (`machine_id`, the account machine
//! id the supervisor lease uses). Each daemon runs the rows pinned to itself on every lease role
//! (holder, standby, provisional), so uniqueness comes from the pin, not from the lease: a job
//! never runs on two machines and never moves to another machine by itself. A job whose machine
//! is offline is not run anywhere; its machine records the missed occurrences when it is back
//! (`cron_missed`). Only an explicit re-pin by the owner moves a job.
//!
//! A NULL pin is a row from before pinning. When the daemon opens its database it pins such
//! rows to the machine they came from ([`Pinning::unpinned_origin`]): the checkpoint source an
//! import recorded in `hub_meta` ([`IMPORT_SOURCE_KEY`]); else this machine when it last held
//! the supervisor lease; else, when the database shows it was imported (an import status file,
//! a `hub.sqlite.pre-move-*` backup) or the lease last left this machine on standby, the
//! holder the lease named (or [`UNKNOWN_MACHINE`]); else, a database nothing was ever imported
//! into, this machine. So a standby's old imported copy of the holder's jobs never becomes the
//! standby's.
//!
//! Run state lives where the job runs. Each machine keeps its own hub database; the holder's
//! checkpoint is imported onto standbys, replacing their database. The holder never runs or
//! edits a job pinned to another machine, so its copy of a standby's job is at best stale: when
//! an import replaces a database, the importing machine's own jobs and their runs are put back
//! from the database it replaced ([`carry_local_jobs`]), so an occurrence is never run twice and
//! `next_run_at` never goes backwards; the machine's own deletions (`cron_job_tombstones`) are
//! applied to the import, so a deleted job does not come back with the holder's copy.
use std::path::Path;
use std::sync::RwLock;

use sqlx::{Connection, SqlitePool};

use crate::error::Result;

/// The pin of a job whose machine is not known: no machine runs it until the owner re-pins it.
pub const UNKNOWN_MACHINE: &str = "unknown";

/// `hub_meta` key holding the machine whose checkpoint was imported into this database.
pub const IMPORT_SOURCE_KEY: &str = "cron_import_source";

/// The supervisor lease role this machine last persisted.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum LastLease {
    /// No lease was ever persisted (an account-less or never-leased install).
    #[default]
    Unknown,
    Holder,
    /// On standby under `holder` (when the lease named it).
    Standby {
        holder: Option<String>,
    },
}

/// The machine this process runs jobs for.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Pinning {
    /// This machine's account machine id; `None` without an enrollment.
    pub machine: Option<String>,
    /// The lease role this machine last persisted.
    pub lease: LastLease,
}

impl Pinning {
    pub fn of(machine: Option<&str>) -> Self {
        Self {
            machine: machine.map(str::to_owned),
            lease: LastLease::Unknown,
        }
    }

    pub fn with_lease(self, lease: LastLease) -> Self {
        Self { lease, ..self }
    }

    /// Whether a job pinned to `machine_id` runs here. An unpinned row (pinned when the
    /// database is opened) is this database's own.
    pub fn owns(&self, machine_id: Option<&str>) -> bool {
        match machine_id {
            None => true,
            Some(machine) => self.machine.as_deref() == Some(machine),
        }
    }

    /// The machine a job is pinned to: `requested` when the caller named one, else this one.
    pub fn pin_for(&self, requested: Option<&str>) -> Option<String> {
        requested
            .map(str::trim)
            .filter(|machine| !machine.is_empty())
            .map(str::to_owned)
            .or_else(|| self.machine.clone())
    }

    /// Why a job pinned to `machine_id` is not this machine's to run or edit.
    pub fn refusal(&self, job_id: &str, machine_id: Option<&str>) -> Option<String> {
        match machine_id {
            _ if self.owns(machine_id) => None,
            Some(UNKNOWN_MACHINE) => Some(format!(
                "cron job {job_id} is pinned to no known machine; re-pin it with machine_id"
            )),
            machine => Some(format!(
                "cron job {job_id} is pinned to machine {}; run or edit it on that machine, or re-pin it with machine_id",
                machine.unwrap_or_default()
            )),
        }
    }

    /// The machine the unpinned rows of this machine's live database came from (see the module
    /// docs). `source` is the import source recorded in the database, `imported` whether the
    /// database shows it was imported. `None` (no enrollment, nothing known) leaves them
    /// unpinned.
    pub fn unpinned_origin(&self, source: Option<&str>, imported: bool) -> Option<String> {
        if let Some(source) = source.map(str::trim).filter(|source| !source.is_empty()) {
            return Some(source.to_owned());
        }
        if self.lease == LastLease::Holder {
            return self.machine.clone();
        }
        self.origin_from_evidence(imported)
    }

    /// [`Pinning::unpinned_origin`] for a database an import just replaced. Replacing happens
    /// at a promotion, when the lease already says this machine holds it, so only the
    /// database's own provenance counts.
    fn replaced_origin(&self, source: Option<&str>, imported: bool) -> Option<String> {
        match source.map(str::trim).filter(|source| !source.is_empty()) {
            Some(source) => Some(source.to_owned()),
            None => self.origin_from_evidence(imported),
        }
    }

    fn origin_from_evidence(&self, imported: bool) -> Option<String> {
        let standby_holder = match &self.lease {
            LastLease::Standby { holder } => Some(holder.as_deref()),
            _ => None,
        };
        if !imported && standby_holder.is_none() {
            return self.machine.clone();
        }
        Some(
            standby_holder
                .flatten()
                .filter(|holder| Some(*holder) != self.machine.as_deref())
                .unwrap_or(UNKNOWN_MACHINE)
                .to_owned(),
        )
    }
}

static CURRENT: RwLock<Option<Pinning>> = RwLock::new(None);

/// Installs this process's pinning (the daemon, before it opens the hub database).
pub fn install(pinning: Pinning) {
    *CURRENT.write().unwrap_or_else(|e| e.into_inner()) = Some(pinning);
}

/// This process's pinning, [`Pinning::default`] (no machine) until one was installed.
pub fn current() -> Pinning {
    CURRENT
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
        .unwrap_or_default()
}

/// The machine `job_id` is pinned to: `None` when there is no such job, `Some(None)` for an
/// unpinned row.
pub async fn job_machine(pool: &SqlitePool, job_id: &str) -> Result<Option<Option<String>>> {
    Ok(sqlx::query_scalar::<_, Option<String>>(
        "SELECT machine_id FROM scheduled_jobs WHERE id = ?",
    )
    .bind(job_id)
    .fetch_optional(pool)
    .await?)
}

/// Why this process may not run or edit `job_id`; `None` when it may (or there is no such job,
/// which the caller reports itself).
pub async fn refusal_for(pool: &SqlitePool, job_id: &str) -> Result<Option<String>> {
    Ok(match job_machine(pool, job_id).await? {
        Some(machine) => current().refusal(job_id, machine.as_deref()),
        None => None,
    })
}

/// Records that this machine deleted its job `job_id` (pinned to `machine_id`), so an import
/// that still carries the holder's copy does not bring it back ([`carry_local_jobs`]).
pub async fn record_tombstone(
    pool: &SqlitePool,
    job_id: &str,
    machine_id: Option<&str>,
) -> Result<()> {
    sqlx::query(
        "INSERT INTO cron_job_tombstones(job_id, machine_id, deleted_at) VALUES(?, ?, ?)
         ON CONFLICT(job_id) DO UPDATE SET machine_id = excluded.machine_id, deleted_at = excluded.deleted_at",
    )
    .bind(job_id)
    .bind(machine_id)
    .bind(crate::storage::now_rfc3339())
    .execute(pool)
    .await?;
    Ok(())
}

/// Forgets the deletion of `job_id`: a job created again under that id is live.
pub async fn forget_tombstone(pool: &SqlitePool, job_id: &str) -> Result<()> {
    sqlx::query("DELETE FROM cron_job_tombstones WHERE job_id = ?")
        .bind(job_id)
        .execute(pool)
        .await?;
    Ok(())
}

/// Pins every unpinned row to `machine`. `updated_at` is left alone: a pin is not an edit. A
/// database from before pinning (an imported copy not migrated yet) has nothing to pin.
/// Returns the rows pinned.
pub async fn adopt_unpinned(
    conn: &mut sqlx::SqliteConnection,
    machine: &str,
) -> std::result::Result<u64, sqlx::Error> {
    if !has_machine_column(conn, "main").await? {
        return Ok(0);
    }
    Ok(
        sqlx::query("UPDATE scheduled_jobs SET machine_id = ? WHERE machine_id IS NULL")
            .bind(machine)
            .execute(&mut *conn)
            .await?
            .rows_affected(),
    )
}

/// Records in a staged import which machine's checkpoint it is, so the importer pins any row
/// the exporter left unpinned to that machine ([`IMPORT_SOURCE_KEY`]).
pub async fn record_import_source(
    conn: &mut sqlx::SqliteConnection,
    source: &str,
) -> std::result::Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO hub_meta(key, value) VALUES(?, ?)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
    )
    .bind(IMPORT_SOURCE_KEY)
    .bind(source)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

async fn has_machine_column(
    conn: &mut sqlx::SqliteConnection,
    schema: &str,
) -> std::result::Result<bool, sqlx::Error> {
    let columns: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM pragma_table_info('scheduled_jobs', ?) WHERE name = 'machine_id'",
    )
    .bind(schema)
    .fetch_one(&mut *conn)
    .await?;
    Ok(columns > 0)
}

async fn import_source(
    conn: &mut sqlx::SqliteConnection,
    schema: &str,
) -> std::result::Result<Option<String>, sqlx::Error> {
    let tables: i64 = sqlx::query_scalar(&format!(
        "SELECT count(*) FROM {schema}.sqlite_master WHERE type = 'table' AND name = 'hub_meta'"
    ))
    .fetch_one(&mut *conn)
    .await?;
    if tables == 0 {
        return Ok(None);
    }
    sqlx::query_scalar(&format!(
        "SELECT value FROM {schema}.hub_meta WHERE key = ?"
    ))
    .bind(IMPORT_SOURCE_KEY)
    .fetch_optional(&mut *conn)
    .await
}

/// Whether the hub directory of `db_path` shows an import: the import status file, or a
/// `<db>.pre-move-<ts>` backup other than `except` (the one this open's swap just made).
fn import_evidence(db_path: &Path, except: Option<&Path>, status_counts: bool) -> bool {
    let (Some(dir), Some(name)) = (db_path.parent(), db_path.file_name()) else {
        return false;
    };
    if status_counts
        && dir
            .join(crate::checkpoint_import::IMPORT_STATUS_FILE)
            .exists()
    {
        return true;
    }
    let backup = format!("{}.pre-move-", name.to_string_lossy());
    let Ok(entries) = std::fs::read_dir(dir) else {
        return false;
    };
    entries.flatten().any(|entry| {
        let file = entry.file_name().to_string_lossy().into_owned();
        let stamp = file.strip_prefix(&backup).unwrap_or_default();
        !stamp.is_empty()
            && stamp.bytes().all(|byte| byte.is_ascii_digit())
            && except != Some(entry.path().as_path())
    })
}

/// What the daemon does once it opened (and migrated) its hub database at `db_path`. When an
/// import replaced the database, `previous` is the replaced file: this machine's own jobs are
/// put back from it ([`carry_local_jobs`]). Then every unpinned row is pinned to the machine it
/// came from ([`Pinning::unpinned_origin`]).
pub async fn settle_opened(
    pool: &SqlitePool,
    db_path: &Path,
    previous: Option<&Path>,
    pinning: &Pinning,
) -> Result<()> {
    let (path, except) = (db_path.to_owned(), previous.map(Path::to_owned));
    let (live_imported, earlier_import) = tokio::task::spawn_blocking(move || {
        (
            import_evidence(&path, None, true),
            import_evidence(&path, except.as_deref(), false),
        )
    })
    .await
    .map_err(|error| crate::error::HubError::message(format!("hub directory: {error}")))?;
    if let Some(previous) = previous {
        let carried = carry_local_jobs(pool, previous, pinning, earlier_import).await?;
        tracing::info!(carried, previous = %previous.display(), "this machine's cron jobs were kept across the imported database");
    }
    let mut conn = pool.acquire().await?;
    let source = import_source(&mut conn, "main").await?;
    let imported = live_imported || previous.is_some();
    if let Some(origin) = pinning.unpinned_origin(source.as_deref(), imported) {
        let pinned = adopt_unpinned(&mut conn, &origin).await?;
        if pinned > 0 {
            tracing::info!(pinned, %origin, "unpinned cron jobs were pinned to the machine they came from");
        }
    }
    Ok(())
}

/// After an import replaced the database (`pool`), puts back this machine's own jobs from the
/// database it replaced (`previous`, kept as `hub.sqlite.pre-move-<ts>`) with their run history:
/// rows pinned to this machine there, and unpinned rows when the replaced database was this
/// machine's own ([`Pinning::unpinned_origin`] with `earlier_import`: whether it was itself an
/// import). A row the import pins to another machine (the owner re-pinned it) is not replaced.
/// Jobs this machine deleted (`cron_job_tombstones`) are removed from the import. Jobs the
/// import pins here that the previous database does not have (created for this machine on the
/// holder) are kept. Returns the jobs carried.
pub async fn carry_local_jobs(
    pool: &SqlitePool,
    previous: &Path,
    pinning: &Pinning,
    earlier_import: bool,
) -> Result<u64> {
    let mut conn = pool.acquire().await?.detach();
    sqlx::query("ATTACH DATABASE ? AS prev")
        .bind(previous.to_string_lossy().into_owned())
        .execute(&mut conn)
        .await?;
    let carried = carry_attached(&mut conn, pinning, earlier_import).await;
    let detached = sqlx::query("DETACH DATABASE prev").execute(&mut conn).await;
    let _ = conn.close().await;
    let carried = carried?;
    detached?;
    Ok(carried)
}

async fn carry_attached(
    conn: &mut sqlx::SqliteConnection,
    pinning: &Pinning,
    earlier_import: bool,
) -> Result<u64> {
    let machine = pinning.machine.as_deref();
    let job_columns = shared_columns(conn, "scheduled_jobs").await?;
    if job_columns.is_empty() {
        return Ok(0);
    }
    let source = import_source(conn, "prev").await?;
    let unpinned_local = pinning
        .replaced_origin(source.as_deref(), earlier_import)
        .is_some_and(|origin| Some(origin.as_str()) == machine);
    let unpinned = if unpinned_local { "1" } else { "0" };
    let prev_pinned = has_machine_column(conn, "prev").await?;
    // `?1` is this machine's id throughout.
    let local_jobs = if prev_pinned {
        format!(
            "SELECT id FROM prev.scheduled_jobs
             WHERE (machine_id IS ?1 AND machine_id IS NOT NULL) OR (machine_id IS NULL AND {unpinned})"
        )
    } else {
        format!("SELECT id FROM prev.scheduled_jobs WHERE {unpinned}")
    };
    let kept = format!(
        "({local_jobs}) AND id NOT IN
            (SELECT id FROM main.scheduled_jobs WHERE machine_id IS NOT NULL AND machine_id IS NOT ?1)"
    );
    let run_columns = shared_columns(conn, "cron_runs").await?;
    let tombstones = shared_columns(conn, "cron_job_tombstones").await?;
    let mut tx = conn.begin().await?;
    let jobs = job_columns.join(", ");
    let carried = sqlx::query(&format!(
        "INSERT OR REPLACE INTO main.scheduled_jobs({jobs})
         SELECT {jobs} FROM prev.scheduled_jobs WHERE id IN {kept}"
    ))
    .bind(machine)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    if machine.is_some() {
        sqlx::query(&format!(
            "UPDATE main.scheduled_jobs SET machine_id = ?1 WHERE machine_id IS NULL AND id IN {kept}"
        ))
        .bind(machine)
        .execute(&mut *tx)
        .await?;
    }
    if !run_columns.is_empty() {
        let runs = run_columns.join(", ");
        sqlx::query(&format!(
            "INSERT OR REPLACE INTO main.cron_runs({runs})
             SELECT {runs} FROM prev.cron_runs WHERE job_id IN {kept}"
        ))
        .bind(machine)
        .execute(&mut *tx)
        .await?;
    }
    if !tombstones.is_empty() {
        sqlx::query(
            "DELETE FROM main.scheduled_jobs WHERE machine_id IS ?1 AND id IN
                (SELECT job_id FROM prev.cron_job_tombstones WHERE machine_id IS ?1)",
        )
        .bind(machine)
        .execute(&mut *tx)
        .await?;
        let columns = tombstones.join(", ");
        sqlx::query(&format!(
            "INSERT OR REPLACE INTO main.cron_job_tombstones({columns})
             SELECT {columns} FROM prev.cron_job_tombstones WHERE machine_id IS ?1"
        ))
        .bind(machine)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(carried)
}

/// The columns `table` has in both `main` and `prev`, so a previous database one migration
/// behind still carries what it has.
async fn shared_columns(conn: &mut sqlx::SqliteConnection, table: &str) -> Result<Vec<String>> {
    let main: Vec<String> = sqlx::query_scalar("SELECT name FROM pragma_table_info(?, 'main')")
        .bind(table)
        .fetch_all(&mut *conn)
        .await?;
    let prev: Vec<String> = sqlx::query_scalar("SELECT name FROM pragma_table_info(?, 'prev')")
        .bind(table)
        .fetch_all(&mut *conn)
        .await?;
    Ok(main
        .into_iter()
        .filter(|column| prev.contains(column))
        .map(|column| format!("\"{column}\""))
        .collect())
}

/// A scratch hub directory for tests, removed on drop.
#[cfg(test)]
pub(crate) struct ScratchDir(pub std::path::PathBuf);

#[cfg(test)]
impl ScratchDir {
    pub(crate) fn new() -> Self {
        let dir = std::env::temp_dir().join(format!("ferryx-cron-pin-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}

#[cfg(test)]
impl Drop for ScratchDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    async fn file_db(dir: &Path, name: &str) -> (SqlitePool, PathBuf) {
        let path = dir.join(name);
        (crate::storage::connect(&path).await.unwrap(), path)
    }

    async fn job(pool: &SqlitePool, id: &str, machine: Option<&str>, next: &str) {
        sqlx::query(
            "INSERT INTO scheduled_jobs(id, expression, payload_json, enabled, next_run_at, machine_id)
             VALUES(?, 'every 1h', '{}', 1, ?, ?)",
        )
        .bind(id)
        .bind(next)
        .bind(machine)
        .execute(pool)
        .await
        .unwrap();
    }

    async fn row(pool: &SqlitePool, id: &str) -> Option<(Option<String>, Option<String>)> {
        sqlx::query_as("SELECT next_run_at, machine_id FROM scheduled_jobs WHERE id = ?")
            .bind(id)
            .fetch_optional(pool)
            .await
            .unwrap()
    }

    async fn pin(pool: &SqlitePool, id: &str) -> Option<String> {
        row(pool, id).await.unwrap().1
    }

    fn standby_under(holder: &str) -> Pinning {
        Pinning::of(Some("m-s")).with_lease(LastLease::Standby {
            holder: Some(holder.into()),
        })
    }

    /// Twenty-six jobs of the holder, unpinned, as an old import left them on every machine.
    async fn imported_copy(dir: &Path) -> (SqlitePool, PathBuf) {
        let (pool, path) = file_db(dir, "hub.sqlite").await;
        for index in 0..26 {
            job(&pool, &format!("pro-{index}"), None, "2026-01-01T00:00:00Z").await;
        }
        (pool, path)
    }

    #[test]
    fn a_pinned_job_is_owned_only_by_its_machine() {
        let here = Pinning::of(Some("m-a"));
        assert!(here.owns(Some("m-a")));
        assert!(!here.owns(Some("m-b")));
        assert!(!here.owns(Some(UNKNOWN_MACHINE)));
        assert!(here.owns(None), "an unpinned row is this database's own");
        assert!(here.refusal("j", Some("m-b")).is_some());
        assert!(here.refusal("j", Some(UNKNOWN_MACHINE)).is_some());
        assert!(here.refusal("j", Some("m-a")).is_none());
        assert_eq!(here.pin_for(None).as_deref(), Some("m-a"));
        assert_eq!(here.pin_for(Some(" m-b ")).as_deref(), Some("m-b"));
        assert_eq!(here.pin_for(Some("  ")).as_deref(), Some("m-a"));
        assert!(!Pinning::default().owns(Some("m-a")));
        assert_eq!(Pinning::default().pin_for(None), None);
    }

    #[test]
    fn unpinned_rows_go_to_their_origin() {
        let lone = Pinning::of(Some("m-a"));
        assert_eq!(lone.unpinned_origin(None, false).as_deref(), Some("m-a"));
        assert_eq!(
            lone.unpinned_origin(None, true).as_deref(),
            Some(UNKNOWN_MACHINE),
            "an imported database with no recorded source is nobody's"
        );
        assert_eq!(
            lone.unpinned_origin(Some("m-x"), false).as_deref(),
            Some("m-x")
        );
        let holder = lone.clone().with_lease(LastLease::Holder);
        assert_eq!(holder.unpinned_origin(None, true).as_deref(), Some("m-a"));
        assert_eq!(
            holder.replaced_origin(None, true).as_deref(),
            Some(UNKNOWN_MACHINE),
            "a promotion's lease says nothing about the replaced copy"
        );
        let standby = standby_under("m-h");
        assert_eq!(standby.unpinned_origin(None, false).as_deref(), Some("m-h"));
        let anonymous = Pinning::of(Some("m-s")).with_lease(LastLease::Standby { holder: None });
        assert_eq!(
            anonymous.unpinned_origin(None, false).as_deref(),
            Some(UNKNOWN_MACHINE)
        );
    }

    /// A never-imported single machine pins its rows to itself; a job pinned elsewhere is never
    /// re-pinned; without an enrollment rows stay unpinned.
    #[tokio::test]
    async fn a_never_imported_machine_pins_its_rows_to_itself() {
        let dir = ScratchDir::new();
        let (pool, path) = file_db(&dir.0, "hub.sqlite").await;
        job(&pool, "legacy", None, "2026-01-01T00:00:00Z").await;
        job(&pool, "theirs", Some("m-b"), "2026-01-01T00:00:00Z").await;
        let here = Pinning::of(Some("m-a"));
        settle_opened(&pool, &path, None, &here).await.unwrap();
        settle_opened(&pool, &path, None, &here).await.unwrap();
        assert_eq!(pin(&pool, "legacy").await.as_deref(), Some("m-a"));
        assert_eq!(pin(&pool, "theirs").await.as_deref(), Some("m-b"));
        crate::storage::close_fully(&pool).await;

        let other = ScratchDir::new();
        let (unenrolled, path) = file_db(&other.0, "hub.sqlite").await;
        job(&unenrolled, "legacy", None, "2026-01-01T00:00:00Z").await;
        settle_opened(&unenrolled, &path, None, &Pinning::default())
            .await
            .unwrap();
        assert_eq!(pin(&unenrolled, "legacy").await, None);
        crate::storage::close_fully(&unenrolled).await;
    }

    /// The blocker: a standby whose database is an old imported copy of the holder's (an
    /// import status file beside it) pins none of the holder's jobs to itself, so its scheduler
    /// claims none of them.
    #[tokio::test]
    async fn a_standby_with_an_imported_copy_runs_none_of_the_holders_jobs() {
        let dir = ScratchDir::new();
        let (pool, path) = imported_copy(&dir.0).await;
        std::fs::write(
            dir.0.join(crate::checkpoint_import::IMPORT_STATUS_FILE),
            b"{}",
        )
        .unwrap();
        let standby = standby_under("m-pro");
        settle_opened(&pool, &path, None, &standby).await.unwrap();
        let pins: Vec<Option<String>> =
            sqlx::query_scalar("SELECT DISTINCT machine_id FROM scheduled_jobs")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert_eq!(pins, [Some("m-pro".to_owned())]);
        let claimed =
            crate::schedule::claim_due_as(&pool, chrono::Utc::now(), std::process::id(), &standby)
                .await
                .unwrap();
        assert!(claimed.is_empty(), "the standby runs none of them");
        crate::storage::close_fully(&pool).await;

        // The same copy on a standby that never saw an import file: the lease alone decides.
        let lone = ScratchDir::new();
        let (pool, path) = imported_copy(&lone.0).await;
        settle_opened(&pool, &path, None, &standby).await.unwrap();
        assert_eq!(pin(&pool, "pro-0").await.as_deref(), Some("m-pro"));
        crate::storage::close_fully(&pool).await;
    }

    /// The holder keeps all its jobs, also when its database was once imported from another
    /// holder (a pre-move backup beside it, no recorded source).
    #[tokio::test]
    async fn the_holder_keeps_its_jobs_even_after_an_old_import() {
        let dir = ScratchDir::new();
        let (pool, path) = imported_copy(&dir.0).await;
        std::fs::write(dir.0.join("hub.sqlite.pre-move-1700000000"), b"old").unwrap();
        let pro = Pinning::of(Some("m-pro")).with_lease(LastLease::Holder);
        settle_opened(&pool, &path, None, &pro).await.unwrap();
        let mine: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM scheduled_jobs WHERE machine_id = 'm-pro'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(mine, 26);
        let claimed =
            crate::schedule::claim_due_as(&pool, chrono::Utc::now(), std::process::id(), &pro)
                .await
                .unwrap();
        assert_eq!(claimed.len(), 26);
        crate::storage::close_fully(&pool).await;
    }

    /// An import records its source, and an unpinned row in it goes to that machine.
    #[tokio::test]
    async fn a_recorded_import_source_decides_first() {
        let dir = ScratchDir::new();
        let (pool, path) = file_db(&dir.0, "hub.sqlite").await;
        job(&pool, "legacy", None, "2026-01-01T00:00:00Z").await;
        let mut conn = pool.acquire().await.unwrap();
        record_import_source(&mut conn, "m-x").await.unwrap();
        drop(conn);
        let holder = Pinning::of(Some("m-a")).with_lease(LastLease::Holder);
        settle_opened(&pool, &path, None, &holder).await.unwrap();
        assert_eq!(pin(&pool, "legacy").await.as_deref(), Some("m-x"));
        crate::storage::close_fully(&pool).await;
    }

    /// An import replaced a standby's database with the holder's copy, which still has the
    /// standby's job at an occurrence the standby already ran: the standby's own row and run
    /// survive, the holder's jobs keep the holder's state, a job created for this machine on
    /// the holder is kept, and a job the owner re-pinned on the holder stays re-pinned.
    #[tokio::test]
    async fn an_import_keeps_this_machines_jobs_and_runs() {
        let dir = ScratchDir::new();
        let previous_path = dir.0.join("hub.sqlite.pre-move-1800000000");
        let (previous, _) = file_db(&dir.0, "hub.sqlite.pre-move-1800000000").await;
        job(&previous, "mine", Some("m-a"), "2026-01-02T10:00:00Z").await;
        job(&previous, "mine-legacy", None, "2026-01-02T10:00:00Z").await;
        job(&previous, "moved", Some("m-a"), "2026-01-02T10:00:00Z").await;
        job(&previous, "holders", Some("m-b"), "2026-01-01T00:00:00Z").await;
        sqlx::query("INSERT INTO cron_runs(id, job_id, status, started_at) VALUES('r-mine', 'mine', 'succeeded', '2026-01-02T09:00:00Z')")
            .execute(&previous)
            .await
            .unwrap();
        crate::storage::close_fully(&previous).await;

        let (imported, path) = file_db(&dir.0, "hub.sqlite").await;
        job(&imported, "mine", Some("m-a"), "2026-01-02T09:00:00Z").await;
        job(&imported, "moved", Some("m-b"), "2026-01-02T09:00:00Z").await;
        job(&imported, "holders", Some("m-b"), "2026-01-02T11:00:00Z").await;
        job(&imported, "new-for-me", Some("m-a"), "2026-01-03T00:00:00Z").await;
        let mut conn = imported.acquire().await.unwrap();
        record_import_source(&mut conn, "m-b").await.unwrap();
        drop(conn);

        let here = Pinning::of(Some("m-a")).with_lease(LastLease::Holder);
        settle_opened(&imported, &path, Some(&previous_path), &here)
            .await
            .unwrap();

        assert_eq!(
            row(&imported, "mine").await.unwrap(),
            (Some("2026-01-02T10:00:00Z".into()), Some("m-a".into())),
            "the occurrence the standby ran is not replayed"
        );
        assert_eq!(
            row(&imported, "mine-legacy").await.unwrap(),
            (Some("2026-01-02T10:00:00Z".into()), Some("m-a".into())),
            "an unpinned row of a never-imported replaced database was this machine's"
        );
        assert_eq!(pin(&imported, "moved").await.as_deref(), Some("m-b"));
        assert_eq!(
            row(&imported, "holders").await.unwrap(),
            (Some("2026-01-02T11:00:00Z".into()), Some("m-b".into())),
            "the holder's own job keeps the holder's state"
        );
        assert!(row(&imported, "new-for-me").await.is_some());
        let runs: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM cron_runs WHERE id = 'r-mine'")
            .fetch_one(&imported)
            .await
            .unwrap();
        assert_eq!(runs, 1, "the standby's run history is carried");
        let attached: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM pragma_database_list WHERE name = 'prev'")
                .fetch_one(&imported)
                .await
                .unwrap();
        assert_eq!(
            attached, 0,
            "no pooled connection keeps the previous database attached"
        );
        crate::storage::close_fully(&imported).await;
    }

    /// The blocker's second path: the replaced database was itself an old import (an earlier
    /// pre-move backup) whose unpinned rows are the holder's. They are not carried over the
    /// fresh import, even though the promotion's lease already says this machine holds it.
    #[tokio::test]
    async fn an_old_imported_copy_is_not_carried_over_a_fresh_import() {
        let dir = ScratchDir::new();
        std::fs::write(dir.0.join("hub.sqlite.pre-move-1700000000"), b"older").unwrap();
        let previous_path = dir.0.join("hub.sqlite.pre-move-1800000000");
        let (previous, _) = file_db(&dir.0, "hub.sqlite.pre-move-1800000000").await;
        job(&previous, "pro-0", None, "2026-01-01T00:00:00Z").await;
        crate::storage::close_fully(&previous).await;
        let (imported, path) = file_db(&dir.0, "hub.sqlite").await;
        job(&imported, "pro-0", Some("m-pro"), "2026-01-05T00:00:00Z").await;

        let promoted = Pinning::of(Some("m-s")).with_lease(LastLease::Holder);
        settle_opened(&imported, &path, Some(&previous_path), &promoted)
            .await
            .unwrap();
        assert_eq!(
            row(&imported, "pro-0").await.unwrap(),
            (Some("2026-01-05T00:00:00Z".into()), Some("m-pro".into()))
        );
        crate::storage::close_fully(&imported).await;
    }

    /// A job pinned here that this machine deleted does not come back with the holder's copy,
    /// and the deletion survives the next import too.
    #[tokio::test]
    async fn a_local_delete_is_not_undone_by_an_import() {
        let dir = ScratchDir::new();
        let previous_path = dir.0.join("hub.sqlite.pre-move-1800000000");
        let (previous, _) = file_db(&dir.0, "hub.sqlite.pre-move-1800000000").await;
        record_tombstone(&previous, "gone", Some("m-s"))
            .await
            .unwrap();
        record_tombstone(&previous, "theirs", Some("m-h"))
            .await
            .unwrap();
        crate::storage::close_fully(&previous).await;
        let (imported, path) = file_db(&dir.0, "hub.sqlite").await;
        job(&imported, "gone", Some("m-s"), "2026-01-05T00:00:00Z").await;
        job(&imported, "theirs", Some("m-h"), "2026-01-05T00:00:00Z").await;

        let here = standby_under("m-h");
        settle_opened(&imported, &path, Some(&previous_path), &here)
            .await
            .unwrap();
        assert!(row(&imported, "gone").await.is_none());
        assert!(
            row(&imported, "theirs").await.is_some(),
            "only this machine's deletions apply"
        );
        let kept: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM cron_job_tombstones WHERE job_id = 'gone' AND machine_id = 'm-s'",
        )
        .fetch_one(&imported)
        .await
        .unwrap();
        assert_eq!(kept, 1, "the tombstone moves into the new database");
        crate::storage::close_fully(&imported).await;
    }
}
