//! Which machine this process runs scheduled jobs for, and which rows are its own.
use std::sync::RwLock;

use sqlx::SqlitePool;

use crate::error::Result;
use crate::process::process_alive;

/// The pin of a job whose machine is not known: no machine runs it until the owner re-pins it.
pub const UNKNOWN_MACHINE: &str = "unknown";

/// SQL predicate over `scheduled_jobs` binding this machine's id: a job pinned to it. An
/// unpinned row is claimed by no enrolled machine until the lease settles its pin; only a
/// machine without an account machine id (nothing to pin to) runs its unpinned rows
/// ([`Pinning::owns`]).
pub const OWNED_JOB: &str = "machine_id IS ?";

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

    /// Whether a job pinned to `machine_id` runs here. An unpinned row runs only on a machine
    /// without an account machine id.
    pub fn owns(&self, machine_id: Option<&str>) -> bool {
        self.machine.as_deref() == machine_id
    }

    /// The machine a job is pinned to: `requested` when the caller named one, else this one.
    pub fn pin_for(&self, requested: Option<&str>) -> Option<String> {
        requested
            .map(str::trim)
            .filter(|machine| !machine.is_empty())
            .map(str::to_owned)
            .or_else(|| self.machine.clone())
    }

    /// Why a job pinned to `machine_id` is not this machine's to run or edit. An unpinned row
    /// is not refused: it waits for its pin, and the owner may still edit or re-pin it.
    pub fn refusal(&self, job_id: &str, machine_id: Option<&str>) -> Option<String> {
        match machine_id {
            None => None,
            _ if self.owns(machine_id) => None,
            Some(UNKNOWN_MACHINE) => Some(format!(
                "cron job {job_id} is pinned to no known machine; re-pin it with machine_id"
            )),
            Some(machine) => Some(format!(
                "cron job {job_id} is pinned to machine {machine}; run or edit it on that machine, or re-pin it with machine_id"
            )),
        }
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

/// How many started jobs run on this computer now, in this process or another. Only those of jobs
/// `pinning` owns: a run of another machine was copied here with that machine's pid.
pub async fn running_jobs(pool: &SqlitePool, pinning: &Pinning) -> Result<usize> {
    let owners: Vec<i64> = sqlx::query_scalar(&format!(
        "SELECT owner_pid FROM cron_runs
          WHERE status = 'running' AND unstarted_occurrence IS NULL AND owner_pid IS NOT NULL
            AND job_id IN (SELECT id FROM scheduled_jobs WHERE {OWNED_JOB})"
    ))
    .bind(&pinning.machine)
    .fetch_all(pool)
    .await?;
    Ok(owners
        .into_iter()
        .filter(|pid| u32::try_from(*pid).is_ok_and(process_alive))
        .count())
}
