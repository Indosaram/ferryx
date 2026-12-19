//! The hub's cron scheduler and cron sockets. They run on every machine whose hub is open,
//! whatever its supervisor lease role (holder, standby, provisional): each machine runs exactly
//! the jobs pinned to it (`ferryx_hub::cron_pin`). The lease decides only when an enrolled
//! machine may start claiming ([`claim_hold_for`]: once it knows its definitions are current)
//! and which machine writes job definitions ([`definition_refusal_for`]). Slack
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

/// Installs the machine this daemon runs cron jobs for (its account machine id), and the rule
/// for which lease roles may write job definitions ([`definition_refusal_now`]).
pub(super) async fn install_pinning() {
    ferryx_hub::cron_pin::install(ferryx_hub::cron_pin::Pinning::of(
        account_machine_id().await.as_deref(),
    ));
    ferryx_hub::cron_pin::install_definition_gate(Some(Arc::new(definition_refusal_now)));
}

/// What the relay's control sessions said about the supervisor lease, latched across
/// disconnects: [`RELAY_LEASE_UNKNOWN`] until a session opened.
static RELAY_LEASE: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(RELAY_LEASE_UNKNOWN);
pub(super) const RELAY_LEASE_UNKNOWN: u8 = 0;
pub(super) const RELAY_LEASE_CAPABLE: u8 = 1;
/// A relay session opened and its relay does not arbitrate the lease: nothing ever will, so
/// this machine is the single writer of its job definitions and the owner of unpinned jobs.
pub(super) const RELAY_LEASE_UNSUPPORTED: u8 = 2;

/// The latch after a relay session advertised `advertised` (`None`: it closed, nothing new).
pub(super) fn next_relay_lease(previous: u8, advertised: Option<bool>) -> u8 {
    match advertised {
        Some(true) => RELAY_LEASE_CAPABLE,
        Some(false) => RELAY_LEASE_UNSUPPORTED,
        None => previous,
    }
}

fn relay_without_lease() -> bool {
    RELAY_LEASE.load(std::sync::atomic::Ordering::SeqCst) == RELAY_LEASE_UNSUPPORTED
}

/// The follower of the bound relay's lease capability; a rebind replaces it.
static RELAY_LEASE_FOLLOWER: std::sync::Mutex<Option<tokio::task::AbortHandle>> =
    std::sync::Mutex::new(None);

/// Follows the lease capability of `relay`'s control sessions into [`RELAY_LEASE`], waking the
/// scheduler on every change.
pub(super) fn follow_relay_lease(relay: &crate::remote::relay_client::RelayClient) {
    let mut capability = relay.subscribe_lease_capability();
    let task = tokio::spawn(async move {
        loop {
            let advertised = *capability.borrow_and_update();
            let previous = RELAY_LEASE.load(std::sync::atomic::Ordering::SeqCst);
            let next = next_relay_lease(previous, advertised);
            if next != previous {
                RELAY_LEASE.store(next, std::sync::atomic::Ordering::SeqCst);
                ferryx_hub::schedule::poke_scheduler();
            }
            if capability.changed().await.is_err() {
                return;
            }
        }
    });
    let previous = RELAY_LEASE_FOLLOWER
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .replace(task.abort_handle());
    if let Some(previous) = previous {
        previous.abort();
    }
    BOOT_TASKS.track(&task);
}

/// The lease role the cron rules read, `None` without a lease client and for a machine whose
/// relay mode is off (no relay arbitrates it, as without a client).
fn arbitrated_role() -> Option<crate::daemon::supervisor_lease_role::Role> {
    let gate = lease_gate()?;
    if gate
        .unavailable()
        .is_some_and(|(code, _)| code == LEASE_RELAY_MODE_OFF)
    {
        return None;
    }
    Some(gate.current_role())
}

/// Why this daemon may not write a job definition, from its lease role.
pub(super) fn definition_refusal_now() -> Option<&'static str> {
    definition_refusal_for(arbitrated_role().as_ref(), relay_without_lease())
}

/// Only one machine writes job definitions: the relay-confirmed holder (a fenced `Holder`),
/// a machine whose relay does not arbitrate the lease (`without_lease`), or one no relay
/// arbitrates at all (`None`). A provisional or not yet confirmed holder may later turn out
/// to be a standby, so it writes nothing that could fork from the holder's copy.
pub(super) fn definition_refusal_for(
    role: Option<&crate::daemon::supervisor_lease_role::Role>,
    without_lease: bool,
) -> Option<&'static str> {
    use crate::daemon::supervisor_lease_role::Role;
    match role {
        None => None,
        Some(Role::Holder { fence }) if *fence > 0 || without_lease => None,
        Some(Role::Holder { .. } | Role::Provisional) => {
            Some(ferryx_hub::cron_pin::UNCONFIRMED_DEFINITION_REFUSAL)
        }
        Some(Role::Standby { .. } | Role::Unleased { .. }) => {
            Some(ferryx_hub::cron_pin::STANDBY_DEFINITION_REFUSAL)
        }
    }
}

/// Hold reason: a standby has not merged a fresh holder checkpoint since it started.
pub(super) const HOLD_FOR_CHECKPOINT: &str = "waiting for a fresh checkpoint from the lease \
     holder (a job may have been re-pinned away while this machine was offline)";
/// Hold reason: the relay has not confirmed this machine as the lease holder yet.
pub(super) const HOLD_FOR_RELAY: &str =
    "waiting for the relay to confirm this machine's supervisor lease";

/// Whether this machine merged a holder checkpoint created at most
/// [`ferryx_hub::cron_pin::DEFINITION_PROPAGATION`] before the merge, since the daemon started.
static MERGED_FRESH: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Whether a checkpoint the holder created at `created` carries every definition change older
/// than one propagation window when merged at `now`.
pub(super) fn fresh_checkpoint(
    created: Option<chrono::DateTime<chrono::Utc>>,
    now: chrono::DateTime<chrono::Utc>,
) -> bool {
    let window = chrono::TimeDelta::from_std(ferryx_hub::cron_pin::DEFINITION_PROPAGATION)
        .unwrap_or_default();
    created.is_some_and(|created| created >= now - window)
}

/// Why this machine's scheduler claims none of its jobs now. An enrolled machine claims only
/// once it knows no job of its own was re-pinned away while it was offline: as the
/// relay-confirmed holder, as a machine no relay arbitrates, or after merging a fresh holder
/// checkpoint (`merged_fresh`). A machine without an account machine id is unaffected.
pub(super) fn claim_hold_for(
    machine: Option<&str>,
    role: Option<&crate::daemon::supervisor_lease_role::Role>,
    without_lease: bool,
    merged_fresh: bool,
) -> Option<&'static str> {
    use crate::daemon::supervisor_lease_role::Role;
    machine?;
    match role {
        None => None,
        Some(Role::Holder { fence }) if *fence > 0 || without_lease => None,
        _ if merged_fresh => None,
        Some(Role::Holder { .. } | Role::Provisional) => Some(HOLD_FOR_RELAY),
        Some(Role::Standby { .. } | Role::Unleased { .. }) => Some(HOLD_FOR_CHECKPOINT),
    }
}

/// The machine whose unpinned jobs the scheduler settles itself: this machine, once the relay
/// granted it a fenced lease (`Holder` with fence > 0), or once a relay session showed that its
/// relay never arbitrates the lease (`without_lease`, a fence-0 holder for good). Nothing else
/// is relay-confirmed here: a fence-0 holder before any relay answer (a missing or reset lease
/// file starts so), provisional, unleased, or no lease client. A standby settles its unpinned jobs from the
/// holder's copy when it merges the holder's checkpoint ([`merge_pulled_definitions`]). A
/// machine without an account machine id runs its unpinned rows itself.
pub(super) fn unpinned_owner(
    role: Option<&crate::daemon::supervisor_lease_role::Role>,
    machine: Option<&str>,
    without_lease: bool,
) -> Option<String> {
    use crate::daemon::supervisor_lease_role::Role;
    match (role, machine) {
        (Some(Role::Holder { fence }), Some(machine)) if *fence > 0 || without_lease => {
            Some(machine.to_owned())
        }
        _ => None,
    }
}

/// Pins the unpinned jobs to [`unpinned_owner`] of `role`. True while some still wait.
pub(super) async fn settle_unpinned_for(
    pool: &ferryx_hub::goals::SqlitePool,
    pinning: &ferryx_hub::cron_pin::Pinning,
    role: Option<&crate::daemon::supervisor_lease_role::Role>,
    without_lease: bool,
) -> bool {
    if pinning.machine.is_none() {
        return false;
    }
    let Some(owner) = unpinned_owner(role, pinning.machine.as_deref(), without_lease) else {
        return ferryx_hub::cron_pin::has_unpinned(pool)
            .await
            .unwrap_or(false);
    };
    match ferryx_hub::cron_pin::settle_unpinned(pool, &owner).await {
        Ok(0) => {}
        Ok(pinned) => {
            tracing::info!(pinned, %owner, "unpinned cron jobs were pinned to this lease holder");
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
        Ok((changed, created)) => {
            *MERGED_CHECKPOINT.lock().unwrap_or_else(|e| e.into_inner()) = Some(stored.id);
            let fresh = fresh_checkpoint(created, chrono::Utc::now())
                && !MERGED_FRESH.swap(true, std::sync::atomic::Ordering::SeqCst);
            if changed > 0 {
                tracing::info!(changed, "the holder's cron job definitions were merged");
            }
            if changed > 0 || fresh {
                ferryx_hub::schedule::poke_scheduler();
            }
        }
        Err(error) => tracing::warn!(%error, "the holder's cron job definitions were not merged"),
    }
}

/// The control.sock answer to `cron_model`: the daemon writes the model override, so its lease
/// role decides whether this machine may write job definitions.
#[cfg(any(unix, test))]
pub(super) async fn cron_model_reply(
    pool: &ferryx_hub::goals::SqlitePool,
    job: &str,
    model: Option<&str>,
) -> Value {
    match ferryx_hub::cron_exec::set_model_override(pool, job, model).await {
        Ok(Some(now)) => json!({"status": "ok", "op": "cron_model", "job": job, "model": now}),
        Ok(None) => json!({"status": "failed", "op": "cron_model", "code": "not_found",
            "error": format!("cron job {job} not found")}),
        Err(error) => json!({"status": "failed", "op": "cron_model", "error": error.to_string()}),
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
        let role = arbitrated_role();
        let without_lease = relay_without_lease();
        let unsettled = settle_unpinned_for(&pool, &pinning, role.as_ref(), without_lease).await;
        let hold = claim_hold_for(
            pinning.machine.as_deref(),
            role.as_ref(),
            without_lease,
            MERGED_FRESH.load(std::sync::atomic::Ordering::SeqCst),
        );
        ferryx_hub::cron_pin::set_claim_hold(hold);
        let wait = if hold.is_some() {
            // A fresh merge, the relay's answer and a role change each wake the loop.
            UNSETTLED_RECHECK
        } else {
            match run_pass(&pool, &pinning, &lanes).await {
                Some(_started) => ferryx_hub::schedule::next_wait_now_as(&pool, &pinning)
                    .await
                    .unwrap_or(std::time::Duration::from_secs(60 * 60)),
                // Stopped by the owner: `hub start` wakes the scheduler.
                None => std::time::Duration::from_secs(60 * 60),
            }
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
