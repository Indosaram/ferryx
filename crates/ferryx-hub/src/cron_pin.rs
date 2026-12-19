//! Which machine runs a scheduled job.
//!
//! Every `scheduled_jobs` row names the machine that runs it (`machine_id`, the account machine
//! id the supervisor lease uses). Each daemon runs the rows pinned to itself on every lease role
//! (holder, standby, provisional), so uniqueness comes from the pin, not from the lease: a job
//! never runs on two machines and never moves to another machine by itself. A job whose machine
//! is offline is not run anywhere; its machine records the missed occurrences when it is back
//! (`cron_missed`).
//!
//! A NULL pin is a row this database's own machine wrote before pinning existed, or while it had
//! no machine id; such rows run here, and the daemon pins them to itself when it opens the
//! database ([`settle_opened`]). A database never carries another machine's rows unpinned:
//! an export pins its unpinned rows to the exporter and an import pins any left to the
//! checkpoint's source machine (or [`UNKNOWN_MACHINE`] when the exporter predates pinning).
//!
//! Run state lives where the job runs. Each machine keeps its own hub database; the holder's
//! checkpoint is imported onto standbys, replacing their database. The holder never runs or
//! edits a job pinned to another machine, so its copy of a standby's job is at best stale: when
//! an import replaces a database, the importing machine's own jobs and their runs are put back
//! from the database it replaced ([`carry_local_jobs`]), so an occurrence is never run twice and
//! `next_run_at` never goes backwards.
use std::path::Path;
use std::sync::RwLock;

use sqlx::{Connection, SqlitePool};

use crate::error::Result;

/// The pin of a row an import carried unpinned from an exporter that predates pinning: its
/// machine is not known, so no machine runs it until someone pins it explicitly.
pub const UNKNOWN_MACHINE: &str = "unknown";

/// The machine this process runs jobs for.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Pinning {
    /// This machine's account machine id; `None` without an enrollment.
    pub machine: Option<String>,
}

impl Pinning {
    pub fn of(machine: Option<&str>) -> Self {
        Self {
            machine: machine.map(str::to_owned),
        }
    }

    /// Whether a job pinned to `machine_id` runs here. An unpinned row is this database's own.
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
        if self.owns(machine_id) {
            return None;
        }
        Some(format!(
            "cron job {job_id} is pinned to machine {}; run or edit it on that machine",
            machine_id.unwrap_or_default()
        ))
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

/// What the daemon does once it opened (and migrated) its hub database. When an import
/// replaced the database (`swapped`), rows the import left unpinned are pinned to
/// [`UNKNOWN_MACHINE`] (they are another machine's) and this machine's own jobs are put back
/// from the replaced database (`previous`, see [`carry_local_jobs`]). Then every unpinned row,
/// written by this machine, is pinned to `machine`: the backfill of rows from before pinning.
pub async fn settle_opened(
    pool: &SqlitePool,
    swapped: bool,
    previous: Option<&Path>,
    machine: Option<&str>,
) -> Result<()> {
    if swapped {
        let mut conn = pool.acquire().await?;
        adopt_unpinned(&mut conn, UNKNOWN_MACHINE).await?;
        drop(conn);
        if let Some(previous) = previous {
            let carried = carry_local_jobs(pool, previous, machine).await?;
            tracing::info!(carried, previous = %previous.display(), "this machine's cron jobs were kept across the imported database");
        }
    }
    if let Some(machine) = machine {
        let mut conn = pool.acquire().await?;
        let pinned = adopt_unpinned(&mut conn, machine).await?;
        if pinned > 0 {
            tracing::info!(
                pinned,
                machine,
                "unpinned cron jobs were pinned to this machine"
            );
        }
    }
    Ok(())
}

/// After an import replaced the database (`pool`), puts back this machine's own jobs from the
/// database it replaced (`previous`, kept as `hub.sqlite.pre-move-<ts>`): every row there pinned
/// to `machine`, or unpinned (written by this machine), replaces the imported copy, with its run
/// history. A replaced database from before pinning had only this machine's rows. Jobs the
/// import pins to `machine` that the previous database does not have (created for this machine
/// on the holder) are kept. Returns the jobs carried.
pub async fn carry_local_jobs(
    pool: &SqlitePool,
    previous: &Path,
    machine: Option<&str>,
) -> Result<u64> {
    let mut conn = pool.acquire().await?.detach();
    sqlx::query("ATTACH DATABASE ? AS prev")
        .bind(previous.to_string_lossy().into_owned())
        .execute(&mut conn)
        .await?;
    let carried = carry_attached(&mut conn, machine).await;
    let detached = sqlx::query("DETACH DATABASE prev").execute(&mut conn).await;
    let _ = conn.close().await;
    let carried = carried?;
    detached?;
    Ok(carried)
}

async fn carry_attached(conn: &mut sqlx::SqliteConnection, machine: Option<&str>) -> Result<u64> {
    let job_columns = shared_columns(conn, "scheduled_jobs").await?;
    if job_columns.is_empty() {
        return Ok(0);
    }
    // A replaced database from before pinning held only this machine's rows.
    let pinned = has_machine_column(conn, "prev").await?;
    let local_jobs = if pinned {
        "SELECT id FROM prev.scheduled_jobs WHERE machine_id IS NULL OR machine_id = ?"
    } else {
        "SELECT id FROM prev.scheduled_jobs"
    };
    let run_columns = shared_columns(conn, "cron_runs").await?;
    let mut tx = conn.begin().await?;
    let jobs = job_columns.join(", ");
    let sql = format!(
        "INSERT OR REPLACE INTO main.scheduled_jobs({jobs})
         SELECT {jobs} FROM prev.scheduled_jobs WHERE id IN ({local_jobs})"
    );
    let mut query = sqlx::query(&sql);
    if pinned {
        query = query.bind(machine);
    }
    let carried = query.execute(&mut *tx).await?.rows_affected();
    if !run_columns.is_empty() {
        let runs = run_columns.join(", ");
        let sql = format!(
            "INSERT OR REPLACE INTO main.cron_runs({runs})
             SELECT {runs} FROM prev.cron_runs WHERE job_id IN ({local_jobs})"
        );
        let mut query = sqlx::query(&sql);
        if pinned {
            query = query.bind(machine);
        }
        query.execute(&mut *tx).await?;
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

#[cfg(test)]
mod tests {
    use super::*;

    async fn file_db(dir: &Path, name: &str) -> (SqlitePool, std::path::PathBuf) {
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

    #[test]
    fn a_pinned_job_is_owned_only_by_its_machine() {
        let here = Pinning::of(Some("m-a"));
        assert!(here.owns(Some("m-a")));
        assert!(!here.owns(Some("m-b")));
        assert!(!here.owns(Some(UNKNOWN_MACHINE)));
        assert!(here.owns(None), "an unpinned row is this database's own");
        assert!(here.refusal("j", Some("m-b")).is_some());
        assert!(here.refusal("j", Some("m-a")).is_none());
        assert_eq!(here.pin_for(None).as_deref(), Some("m-a"));
        assert_eq!(here.pin_for(Some(" m-b ")).as_deref(), Some("m-b"));
        assert_eq!(here.pin_for(Some("  ")).as_deref(), Some("m-a"));
        assert!(!Pinning::default().owns(Some("m-a")));
        assert_eq!(Pinning::default().pin_for(None), None);
    }

    /// The backfill: rows from before pinning are pinned to the machine that opens its own
    /// database; a job pinned elsewhere is never re-pinned.
    #[tokio::test]
    async fn opening_pins_unpinned_rows_to_this_machine_only() {
        let pool = crate::storage::memory().await.unwrap();
        job(&pool, "legacy", None, "2026-01-01T00:00:00Z").await;
        job(&pool, "theirs", Some("m-b"), "2026-01-01T00:00:00Z").await;
        settle_opened(&pool, false, None, Some("m-a"))
            .await
            .unwrap();
        settle_opened(&pool, false, None, Some("m-a"))
            .await
            .unwrap();
        assert_eq!(
            row(&pool, "legacy").await.unwrap().1.as_deref(),
            Some("m-a")
        );
        assert_eq!(
            row(&pool, "theirs").await.unwrap().1.as_deref(),
            Some("m-b")
        );

        let unenrolled = crate::storage::memory().await.unwrap();
        job(&unenrolled, "legacy", None, "2026-01-01T00:00:00Z").await;
        settle_opened(&unenrolled, false, None, None).await.unwrap();
        assert_eq!(row(&unenrolled, "legacy").await.unwrap().1, None);
    }

    /// An import replaced a standby's database with the holder's copy, which still has the
    /// standby's job at an occurrence the standby already ran, plus a holder job the exporter
    /// left unpinned (an exporter from before pinning): the standby's own row and run survive,
    /// the holder's jobs keep the holder's state and are never run here, and a job created for
    /// this machine on the holder is kept.
    #[tokio::test]
    async fn an_import_keeps_this_machines_jobs_and_runs() {
        let dir =
            std::env::temp_dir().join(format!("ferryx-cron-pin-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let (previous, previous_path) = file_db(&dir, "previous.sqlite").await;
        job(&previous, "mine", Some("m-a"), "2026-01-02T10:00:00Z").await;
        job(&previous, "mine-legacy", None, "2026-01-02T10:00:00Z").await;
        job(&previous, "holders", Some("m-b"), "2026-01-01T00:00:00Z").await;
        sqlx::query("INSERT INTO cron_runs(id, job_id, status, started_at) VALUES('r-mine', 'mine', 'succeeded', '2026-01-02T09:00:00Z')")
            .execute(&previous)
            .await
            .unwrap();
        crate::storage::close_fully(&previous).await;

        let (imported, _) = file_db(&dir, "imported.sqlite").await;
        job(&imported, "mine", Some("m-a"), "2026-01-02T09:00:00Z").await;
        job(
            &imported,
            "mine-legacy",
            Some("m-a"),
            "2026-01-02T09:00:00Z",
        )
        .await;
        job(&imported, "holders", Some("m-b"), "2026-01-02T11:00:00Z").await;
        job(&imported, "holders-legacy", None, "2026-01-02T11:00:00Z").await;
        job(&imported, "new-for-me", Some("m-a"), "2026-01-03T00:00:00Z").await;

        settle_opened(&imported, true, Some(&previous_path), Some("m-a"))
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
            "an unpinned row of the replaced database was this machine's"
        );
        assert_eq!(
            row(&imported, "holders").await.unwrap(),
            (Some("2026-01-02T11:00:00Z".into()), Some("m-b".into())),
            "the holder's own job keeps the holder's state"
        );
        assert_eq!(
            row(&imported, "holders-legacy").await.unwrap().1.as_deref(),
            Some(UNKNOWN_MACHINE),
            "an imported unpinned row is never taken for this machine's"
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
        let _ = std::fs::remove_dir_all(&dir);
    }
}
