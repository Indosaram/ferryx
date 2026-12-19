//! Which machine runs a scheduled job.
//!
//! Every `scheduled_jobs` row names the machine that runs it (`machine_id`, the account machine
//! id the supervisor lease uses). Each daemon runs the rows pinned to itself on every lease role,
//! so uniqueness comes from the pin, not from the lease: a job never runs on two machines and
//! never moves to another machine by itself. A row with no machine (written before pinning
//! existed) runs only where the database is authoritative (the lease holder, or an install
//! without a lease), which pins it to itself the first time it claims ([`adopt_unpinned`]).
//!
//! Run state lives where the job runs. The hub database is replicated one way, holder to
//! standby, and only swapped in at a promotion, so a standby's own jobs advance in its local
//! database while the holder keeps a stale copy of them. [`carry_local_jobs`] keeps that local
//! state across the promotion's database swap, so an occurrence is never run twice and a
//! definition never regresses to the holder's copy.
use std::path::Path;
use std::sync::RwLock;

use sqlx::{Connection, SqlitePool};

use crate::error::Result;

/// The machine this process runs jobs for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pinning {
    /// This machine's account machine id; `None` without an enrollment.
    pub machine: Option<String>,
    /// Whether this database is authoritative here, so its unpinned rows run here.
    pub runs_unpinned: bool,
}

impl Default for Pinning {
    /// A process that installed nothing (a test, a replay tool): unpinned rows only.
    fn default() -> Self {
        Self {
            machine: None,
            runs_unpinned: true,
        }
    }
}

impl Pinning {
    /// Whether a job pinned to `machine_id` runs here.
    pub fn owns(&self, machine_id: Option<&str>) -> bool {
        match machine_id {
            None => self.runs_unpinned,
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
        Some(match machine_id {
            Some(machine) => {
                format!("cron job {job_id} is pinned to machine {machine}; run or edit it there")
            }
            None => format!(
                "cron job {job_id} is not pinned to a machine yet; the supervisor holder pins it"
            ),
        })
    }
}

static CURRENT: RwLock<Option<Pinning>> = RwLock::new(None);

/// Installs this process's pinning; the daemon refreshes it on every scheduler pass.
pub fn install(pinning: Pinning) {
    *CURRENT.write().unwrap_or_else(|e| e.into_inner()) = Some(pinning);
}

/// This process's pinning, [`Pinning::default`] until one was installed.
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
    Ok(
        sqlx::query_scalar::<_, Option<String>>("SELECT machine_id FROM scheduled_jobs WHERE id = ?")
            .bind(job_id)
            .fetch_optional(pool)
            .await?,
    )
}

/// Pins every unpinned row to `machine`. Only the machine whose database is authoritative calls
/// it (see [`Pinning::runs_unpinned`]): a standby's rows may be a stale copy of another
/// machine's jobs. `updated_at` is left alone: a pin is not an edit. A database from before
/// pinning (an imported copy not migrated yet) has nothing to pin. Returns the rows pinned.
pub async fn adopt_unpinned(
    conn: &mut sqlx::SqliteConnection,
    machine: &str,
) -> std::result::Result<u64, sqlx::Error> {
    let pinnable: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM pragma_table_info('scheduled_jobs') WHERE name = 'machine_id'",
    )
    .fetch_one(&mut *conn)
    .await?;
    if pinnable == 0 {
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

/// After a promotion swapped an imported database in (`pool`), puts back this machine's own jobs
/// from the database it replaced (`previous`, kept as `hub.sqlite.pre-move-<ts>`): every row
/// pinned to `machine` there replaces the imported copy, with its run history. The import is the
/// holder's copy, and the holder never runs, edits or reschedules a job pinned to another
/// machine, so its copy of this machine's jobs is at best stale; taking it would replay
/// occurrences this machine already ran. Jobs the import pins to `machine` that the previous
/// database does not have (created for this machine elsewhere) are kept. Returns the jobs kept.
pub async fn carry_local_jobs(pool: &SqlitePool, previous: &Path, machine: &str) -> Result<u64> {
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

async fn carry_attached(conn: &mut sqlx::SqliteConnection, machine: &str) -> Result<u64> {
    let job_columns = shared_columns(conn, "scheduled_jobs").await?;
    if !job_columns.iter().any(|column| column == "machine_id") {
        // The replaced database predates pinning: nothing in it is pinned to this machine.
        return Ok(0);
    }
    let run_columns = shared_columns(conn, "cron_runs").await?;
    let mut tx = conn.begin().await?;
    let jobs = job_columns.join(", ");
    let carried = sqlx::query(&format!(
        "INSERT OR REPLACE INTO main.scheduled_jobs({jobs})
         SELECT {jobs} FROM prev.scheduled_jobs WHERE machine_id = ?"
    ))
    .bind(machine)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    if !run_columns.is_empty() {
        let runs = run_columns.join(", ");
        sqlx::query(&format!(
            "INSERT OR REPLACE INTO main.cron_runs({runs})
             SELECT {runs} FROM prev.cron_runs
              WHERE job_id IN (SELECT id FROM prev.scheduled_jobs WHERE machine_id = ?)"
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
    let main: Vec<String> = sqlx::query_scalar("SELECT name FROM pragma_table_info(?)")
        .bind(table)
        .fetch_all(&mut *conn)
        .await?;
    let prev: Vec<String> =
        sqlx::query_scalar("SELECT name FROM pragma_table_info(?, 'prev')")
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

    async fn next_run(pool: &SqlitePool, id: &str) -> Option<(Option<String>, Option<String>)> {
        sqlx::query_as("SELECT next_run_at, machine_id FROM scheduled_jobs WHERE id = ?")
            .bind(id)
            .fetch_optional(pool)
            .await
            .unwrap()
    }

    #[test]
    fn a_pinned_job_is_owned_only_by_its_machine_and_an_unpinned_one_only_where_authoritative() {
        let standby = Pinning {
            machine: Some("m-a".into()),
            runs_unpinned: false,
        };
        assert!(standby.owns(Some("m-a")));
        assert!(!standby.owns(Some("m-b")));
        assert!(!standby.owns(None), "a standby never runs an unpinned row");
        assert!(standby.refusal("j", Some("m-b")).is_some());
        assert_eq!(standby.pin_for(None).as_deref(), Some("m-a"));
        assert_eq!(standby.pin_for(Some(" m-b ")).as_deref(), Some("m-b"));
        assert_eq!(standby.pin_for(Some("  ")).as_deref(), Some("m-a"));

        let holder = Pinning {
            runs_unpinned: true,
            ..standby
        };
        assert!(holder.owns(None));
        assert!(!holder.owns(Some("m-b")), "the lease never moves a pinned job");
        assert!(Pinning::default().owns(None));
        assert!(!Pinning::default().owns(Some("m-a")));
    }

    /// The backfill: an authoritative machine pins every unpinned row to itself, and only those.
    #[tokio::test]
    async fn adopting_pins_only_unpinned_rows() {
        let pool = crate::storage::memory().await.unwrap();
        job(&pool, "legacy", None, "2026-01-01T00:00:00Z").await;
        job(&pool, "theirs", Some("m-b"), "2026-01-01T00:00:00Z").await;
        let mut conn = pool.acquire().await.unwrap();
        assert_eq!(adopt_unpinned(&mut conn, "m-a").await.unwrap(), 1);
        assert_eq!(adopt_unpinned(&mut conn, "m-a").await.unwrap(), 0);
        drop(conn);
        assert_eq!(
            next_run(&pool, "legacy").await.unwrap().1.as_deref(),
            Some("m-a")
        );
        assert_eq!(
            next_run(&pool, "theirs").await.unwrap().1.as_deref(),
            Some("m-b"),
            "a job pinned elsewhere is never re-pinned"
        );
    }

    /// A promotion swaps in the holder's copy, which still has this machine's job at an
    /// occurrence the standby already ran: the standby's own row and run survive the swap, the
    /// holder's own jobs and a job created for this machine on the holder come from the import.
    #[tokio::test]
    async fn a_promotion_swap_keeps_this_machines_jobs_and_runs() {
        let dir = tempfile::tempdir().unwrap();
        let (previous, previous_path) = file_db(dir.path(), "previous.sqlite").await;
        job(&previous, "mine", Some("m-a"), "2026-01-02T10:00:00Z").await;
        job(&previous, "holders", Some("m-b"), "2026-01-01T00:00:00Z").await;
        sqlx::query("INSERT INTO cron_runs(id, job_id, status, started_at) VALUES('r-mine', 'mine', 'succeeded', '2026-01-02T09:00:00Z')")
            .execute(&previous)
            .await
            .unwrap();
        crate::storage::close_fully(&previous).await;

        let (imported, _) = file_db(dir.path(), "imported.sqlite").await;
        job(&imported, "mine", Some("m-a"), "2026-01-02T09:00:00Z").await;
        job(&imported, "holders", Some("m-b"), "2026-01-02T11:00:00Z").await;
        job(&imported, "new-for-me", Some("m-a"), "2026-01-03T00:00:00Z").await;

        let carried = carry_local_jobs(&imported, &previous_path, "m-a")
            .await
            .unwrap();

        assert_eq!(carried, 1);
        assert_eq!(
            next_run(&imported, "mine").await.unwrap().0.as_deref(),
            Some("2026-01-02T10:00:00Z"),
            "the occurrence the standby ran is not replayed"
        );
        assert_eq!(
            next_run(&imported, "holders").await.unwrap().0.as_deref(),
            Some("2026-01-02T11:00:00Z"),
            "the holder's own job keeps the holder's state"
        );
        assert!(next_run(&imported, "new-for-me").await.is_some());
        let runs: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM cron_runs WHERE id = 'r-mine'")
            .fetch_one(&imported)
            .await
            .unwrap();
        assert_eq!(runs, 1, "the standby's run history is carried");
        let attached: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM pragma_database_list WHERE name = 'prev'")
            .fetch_one(&imported)
            .await
            .unwrap();
        assert_eq!(attached, 0, "no pooled connection keeps the previous database attached");
    }
}
