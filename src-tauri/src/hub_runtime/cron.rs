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

/// The pool the running scheduler uses: what a standby merges the holder's pulled job
/// definitions into ([`merge_pulled_definitions`]). Cleared when the hub parks.
static CRON_POOL: std::sync::RwLock<Option<ferryx_hub::goals::SqlitePool>> =
    std::sync::RwLock::new(None);

/// The newest pulled checkpoint whose definitions were merged.
static MERGED_CHECKPOINT: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

/// How often a scheduler with unpinned jobs looks at the lease again while no holder is
/// confirmed (besides every role change of the lease client).
const UNSETTLED_RECHECK: std::time::Duration = std::time::Duration::from_secs(60);

/// Installs the machine this daemon runs cron jobs for: its account machine id.
pub(super) async fn install_pinning() {
    ferryx_hub::cron_pin::install(ferryx_hub::cron_pin::Pinning::of(
        account_machine_id().await.as_deref(),
    ));
}

/// The machine unpinned jobs belong to, from relay-confirmed lease facts only: this machine
/// when the relay granted it the lease (or there is no lease client at all: a single,
/// never-leased machine), the holder a relay answer named while on standby (on a free lease,
/// the row's last holder). `None` while nothing is confirmed (provisional, unknown holder,
/// relay unavailable) and for a machine without an account machine id, which runs its
/// unpinned rows itself.
pub(super) fn unpinned_owner(
    role: Option<&crate::daemon::supervisor_lease_role::Role>,
    machine: Option<&str>,
) -> Option<String> {
    use crate::daemon::supervisor_lease_role::Role;
    let machine = machine?;
    match role {
        None | Some(Role::Holder { .. }) => Some(machine.to_owned()),
        Some(Role::Standby {
            holder_machine_id: Some(holder),
            ..
        }) => Some(holder.clone()),
        Some(Role::Provisional | Role::Standby { .. } | Role::Unleased { .. }) => None,
    }
}

/// Pins the unpinned jobs to [`unpinned_owner`] of `role`. True while some still wait.
pub(super) async fn settle_unpinned_for(
    pool: &ferryx_hub::goals::SqlitePool,
    pinning: &ferryx_hub::cron_pin::Pinning,
    role: Option<&crate::daemon::supervisor_lease_role::Role>,
) -> bool {
    if pinning.machine.is_none() {
        return false;
    }
    let Some(owner) = unpinned_owner(role, pinning.machine.as_deref()) else {
        return ferryx_hub::cron_pin::has_unpinned(pool)
            .await
            .unwrap_or(false);
    };
    match ferryx_hub::cron_pin::settle_unpinned(pool, &owner).await {
        Ok(0) => {}
        Ok(pinned) => {
            tracing::info!(pinned, %owner, "unpinned cron jobs were pinned to the confirmed lease holder");
        }
        Err(error) => tracing::warn!(%error, "unpinned cron jobs were not settled"),
    }
    false
}

/// After a standby stored the holder's checkpoint: merges its job definitions into this
/// machine's database (`ferryx_hub::cron_pin::merge_checkpoint`), once per checkpoint.
pub(super) async fn merge_pulled_definitions() {
    let Some(pool) = CRON_POOL.read().unwrap_or_else(|e| e.into_inner()).clone() else {
        return;
    };
    let Some(stored) = crate::supervisor_checkpoint::shared().local() else {
        return;
    };
    let merged = MERGED_CHECKPOINT
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    if !stored.pulled || merged.as_deref() == Some(stored.id.as_str()) {
        return;
    }
    let Some(dir) = crate::supervisor_checkpoint::checkpoint_dir() else {
        return;
    };
    let archive = crate::supervisor_checkpoint::CheckpointStore::new(dir).path_of(&stored.id);
    let pinning = ferryx_hub::cron_pin::current();
    match ferryx_hub::cron_pin::merge_checkpoint(&pool, &archive, &pinning).await {
        Ok(changed) => {
            *MERGED_CHECKPOINT.lock().unwrap_or_else(|e| e.into_inner()) = Some(stored.id);
            if changed > 0 {
                tracing::info!(changed, "the holder's cron job definitions were merged");
                ferryx_hub::schedule::poke_scheduler();
            }
        }
        Err(error) => tracing::warn!(%error, "the holder's cron job definitions were not merged"),
    }
}

/// Forgets the scheduler's pool when the hub parks.
pub(super) fn forget_cron_pool() {
    *CRON_POOL.write().unwrap_or_else(|e| e.into_inner()) = None;
}

/// Starts the scheduler and the cron sockets on `pool`, replacing the ones already running.
pub(super) fn start_cron(pool: ferryx_hub::goals::SqlitePool) {
    CRON_TASKS.abort_all();
    *CRON_POOL.write().unwrap_or_else(|e| e.into_inner()) = Some(pool.clone());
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
        // Subscribed before the role is read, so a role change from here on wakes the loop.
        let mut roles = lease_handle().map(|handle| handle.subscribe());
        let role = lease_gate().map(|gate| gate.current_role());
        let unsettled = settle_unpinned_for(&pool, &pinning, role.as_ref()).await;
        let wait = match run_pass(&pool, &pinning, &lanes).await {
            Some(_started) => ferryx_hub::schedule::next_wait_now_as(&pool, &pinning)
                .await
                .unwrap_or(std::time::Duration::from_secs(60 * 60)),
            // Stopped by the owner: `hub start` wakes the scheduler.
            None => std::time::Duration::from_secs(60 * 60),
        };
        let wait = if unsettled {
            wait.min(UNSETTLED_RECHECK)
        } else {
            wait
        };
        let role_changed = async {
            let alive = match roles.as_mut() {
                Some(roles) => roles.changed().await.is_ok(),
                None => false,
            };
            if !alive {
                std::future::pending::<()>().await;
            }
        };
        tokio::select! {
            _ = tokio::time::sleep(wait) => {}
            _ = ferryx_hub::schedule::scheduler_wake().notified() => {}
            () = role_changed => {}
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
