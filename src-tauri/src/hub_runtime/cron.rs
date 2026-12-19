//! The hub's cron scheduler and cron sockets. They run on every machine whose hub is open,
//! whatever its supervisor lease role (holder, standby, provisional): each machine runs exactly
//! the jobs pinned to it (`ferryx_hub::cron_pin`), so the lease decides nothing here. Slack
//! Socket Mode, the supervisor and `:9119` stay with the generation, on the lease holder only.
//! An owner-stopped hub (`hub_stopped=1`) runs no cron.
use super::*;

/// The scheduler and cron sockets of the open hub: restarted on the new pool when a promotion
/// swaps an imported database in, aborted when the hub parks, retired at a handover commit.
pub(super) static CRON_TASKS: ferryx_hub::lifecycle::TaskRegistry =
    ferryx_hub::lifecycle::TaskRegistry::new();

/// Concurrency of one scheduler: fast `no_agent` jobs and long-running or agent-backed ones.
pub(super) struct CronLanes {
    fast: Arc<tokio::sync::Semaphore>,
    slow: Arc<tokio::sync::Semaphore>,
}

impl Default for CronLanes {
    fn default() -> Self {
        Self {
            fast: Arc::new(tokio::sync::Semaphore::new(8)),
            slow: Arc::new(tokio::sync::Semaphore::new(2)),
        }
    }
}

/// Installs the machine this daemon runs cron jobs for: its account machine id, and the lease
/// role it last persisted, which decides where a database's unpinned jobs came from.
pub(super) async fn install_pinning() {
    use crate::daemon::supervisor_lease_client::{lease_file_path, load_persisted};
    use crate::daemon::supervisor_lease_role::LastRole;
    use ferryx_hub::cron_pin::LastLease;
    let lease = match load_persisted(lease_file_path()).await {
        None => LastLease::Unknown,
        Some(persisted) => match persisted.last_role {
            LastRole::Holder => LastLease::Holder,
            LastRole::Standby => LastLease::Standby {
                holder: persisted.holder_machine_id,
            },
            LastRole::Unleased => LastLease::Unknown,
        },
    };
    ferryx_hub::cron_pin::install(
        ferryx_hub::cron_pin::Pinning::of(account_machine_id().await.as_deref()).with_lease(lease),
    );
}

/// Starts the scheduler and the cron sockets on `pool`, replacing the ones already running.
pub(super) fn start_cron(pool: ferryx_hub::goals::SqlitePool) {
    CRON_TASKS.abort_all();
    #[cfg(unix)]
    for path in ferryx_hub::schedule::native_socket_paths(&home_dir()) {
        CRON_TASKS.track(&tokio::spawn(
            ferryx_hub::lifecycle::serve_native_socket_with_retry(
                path,
                pool.clone(),
                Default::default(),
            ),
        ));
    }
    CRON_TASKS.track(&tokio::spawn(run_scheduler(pool)));
}

async fn run_scheduler(pool: ferryx_hub::goals::SqlitePool) {
    let lanes = CronLanes::default();
    loop {
        let pinning = ferryx_hub::cron_pin::current();
        let wait = match run_pass(&pool, &pinning, &lanes).await {
            Some(_started) => ferryx_hub::schedule::next_wait_now_as(&pool, &pinning)
                .await
                .unwrap_or(std::time::Duration::from_secs(60 * 60)),
            // Stopped by the owner: `hub start` wakes the scheduler.
            None => std::time::Duration::from_secs(60 * 60),
        };
        tokio::select! {
            _ = tokio::time::sleep(wait) => {}
            _ = ferryx_hub::schedule::scheduler_wake().notified() => {}
        }
    }
}

/// One scheduler pass: claims the due jobs `pinning` owns and starts each on its lane. Returns
/// the started runs, `None` when the owner stopped the hub (nothing is claimed).
pub(super) async fn run_pass(
    pool: &ferryx_hub::goals::SqlitePool,
    pinning: &ferryx_hub::cron_pin::Pinning,
    lanes: &CronLanes,
) -> Option<Vec<tokio::task::JoinHandle<()>>> {
    let forced_on = std::env::var("FERRYX_HUB").ok().as_deref() == Some("on");
    if !forced_on
        && ferryx_hub::control::stopped_by_owner(pool)
            .await
            .unwrap_or(true)
    {
        return None;
    }
    let claimed = match ferryx_hub::schedule::claim_due_now_as(pool, pinning).await {
        Ok(claimed) => claimed,
        Err(error) => {
            tracing::warn!(%error, "cron claim failed");
            return Some(Vec::new());
        }
    };
    let mut started = Vec::with_capacity(claimed.len());
    for job in claimed {
        let lane = if ferryx_hub::schedule::is_long_running_job(pool, &job.id).await {
            Arc::clone(&lanes.slow)
        } else {
            Arc::clone(&lanes.fast)
        };
        let pool = pool.clone();
        started.push(tokio::spawn(async move {
            let Ok(_permit) = lane.acquire_owned().await else {
                return;
            };
            let job_id = job.id.clone();
            match ferryx_hub::schedule::execute_claimed_now(&pool, job).await {
                Ok(Some(item)) => {
                    let error = post_cron_delivery(&item).await;
                    if let Err(error) =
                        ferryx_hub::schedule::remember_delivery(&pool, &item.job_id, error.as_deref())
                            .await
                    {
                        tracing::warn!(%error, job_id = %item.job_id, "cron delivery was not recorded");
                    }
                }
                Ok(None) => {}
                Err(error) => {
                    tracing::warn!(%error, job_id = %job_id, "cron job execution failed");
                }
            }
        }));
    }
    Some(started)
}
