//! The hub's cron scheduler and cron sockets. They run on every machine whose hub is open,
//! whatever its supervisor lease role (holder, standby, provisional): each machine runs exactly
//! the jobs pinned to it (`ferryx_hub::cron_pin`). The lease decides only when an enrolled
//! machine may start claiming ([`claim_hold_for`]: once it knows its definitions are current)
//! and which machine writes job definitions ([`definition_refusal_for`]). Slack
//! Socket Mode, the supervisor and `:9119` stay with the generation, on the lease holder only.
//! An owner-stopped hub (`hub_stopped=1`) runs no cron.
use super::*;

/// Concurrency of the scheduler: fast `no_agent` jobs and long-running or agent-backed ones.
pub(super) struct CronLanes {
    fast: Arc<tokio::sync::Semaphore>,
    slow: Arc<tokio::sync::Semaphore>,
    /// Read by every claim until its job starts or is given back.
    waiting: Arc<tokio::sync::RwLock<()>>,
}

impl Default for CronLanes {
    fn default() -> Self {
        Self {
            fast: Arc::new(tokio::sync::Semaphore::new(8)),
            slow: Arc::new(tokio::sync::Semaphore::new(2)),
            waiting: Arc::default(),
        }
    }
}

impl CronLanes {
    /// Starts no further job: every claim still waiting for its lane is given back.
    fn close(&self) {
        self.fast.close();
        self.slow.close();
    }
}

/// The lanes of this daemon's scheduler, kept across its restarts: a job outlives the scheduler
/// that started it. One set per thread under `cfg(test)`, as [`cron_runs`].
fn cron_lanes() -> &'static CronLanes {
    #[cfg(not(test))]
    {
        static LANES: std::sync::LazyLock<CronLanes> = std::sync::LazyLock::new(Default::default);
        &LANES
    }
    #[cfg(test)]
    {
        thread_local! {
            static LANES: &'static CronLanes = Box::leak(Box::default());
        }
        LANES.with(|lanes| *lanes)
    }
}

/// The newest pulled checkpoint whose definitions were merged, and when the holder created it.
static MERGED_CHECKPOINT: BotSlot<(String, Option<std::time::SystemTime>)> = BotSlot::new();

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
/// disconnects and seeded at boot from the last answer this machine stored
/// ([`ferryx_hub::cron_pin::relay_lease_answer`]): [`RELAY_LEASE_UNKNOWN`] until either.
static RELAY_LEASE: std::sync::atomic::AtomicU8 =
    std::sync::atomic::AtomicU8::new(RELAY_LEASE_UNKNOWN);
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

/// The latch at boot: the stored answer of an earlier session until this boot's relay answers.
pub(super) fn seeded_relay_lease(current: u8, stored: Option<bool>) -> u8 {
    if current == RELAY_LEASE_UNKNOWN {
        next_relay_lease(current, stored)
    } else {
        current
    }
}

fn relay_without_lease() -> bool {
    RELAY_LEASE.load(std::sync::atomic::Ordering::SeqCst) == RELAY_LEASE_UNSUPPORTED
}

/// The follower of the bound relay's lease capability; a rebind replaces it.
static RELAY_LEASE_FOLLOWER: std::sync::Mutex<Option<tokio::task::AbortHandle>> =
    std::sync::Mutex::new(None);

/// Follows the lease capability of `relay`'s control sessions into [`RELAY_LEASE`], waking the
/// scheduler on every change. A session back after one lost for longer than
/// [`ferryx_hub::cron_pin::DEFINITION_PROPAGATION`] (wall clock, so a sleep counts) re-arms
/// the claim hold, and every reconnect pulls the holder's checkpoint at once.
pub(super) fn follow_relay_lease(relay: &crate::remote::relay_client::RelayClient) {
    let mut capability = relay.subscribe_lease_capability();
    let task = ferryx_foundation::task::spawn(ferryx_hub::running_bot::carry(async move {
        let mut lost_at: Option<std::time::SystemTime> = None;
        loop {
            let advertised = *capability.borrow_and_update();
            let previous = RELAY_LEASE.load(std::sync::atomic::Ordering::SeqCst);
            let next = next_relay_lease(previous, advertised);
            if next != previous {
                RELAY_LEASE.store(next, std::sync::atomic::Ordering::SeqCst);
                ferryx_hub::schedule::poke_scheduler();
            }
            match advertised {
                None => {
                    lost_at.get_or_insert_with(std::time::SystemTime::now);
                }
                Some(_) => {
                    if let Some(lost_at) = lost_at.take() {
                        let lost_for = std::time::SystemTime::now()
                            .duration_since(lost_at)
                            .unwrap_or_default();
                        if lost_for > ferryx_hub::cron_pin::DEFINITION_PROPAGATION {
                            rearm_claim_hold("the relay session was lost");
                        }
                        refresh_definitions();
                    }
                }
            }
            if capability.changed().await.is_err() {
                return;
            }
        }
    }));
    let previous = RELAY_LEASE_FOLLOWER
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .replace(task.abort_handle());
    if let Some(previous) = previous {
        previous.abort();
    }
    BOOT_TASKS.track(&task);
}

/// Pulls the holder's checkpoint now on a standby (and merges its definitions), so a re-armed
/// hold usually clears within seconds.
fn refresh_definitions() {
    let standby = matches!(
        arbitrated_role(),
        Some(crate::daemon::supervisor_lease_role::Role::Standby { .. })
    );
    if standby {
        BOOT_TASKS.track(&ferryx_foundation::task::spawn(
            ferryx_hub::running_bot::carry(pull_and_merge_definitions()),
        ));
    }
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

/// What the cron rules read about this machine and its lease.
#[derive(Debug, Clone, Copy)]
pub(super) struct LeaseFacts<'a> {
    /// This machine's account machine id; `None` without an enrollment.
    pub machine: Option<&'a str>,
    /// The arbitrated lease role; `None` when no relay arbitrates (no client, relay mode off).
    pub role: Option<&'a crate::daemon::supervisor_lease_role::Role>,
    /// A relay session said (now or last boot) that its relay never arbitrates the lease.
    pub without_lease: bool,
    /// The relay last counted one machine in the account: no other machine can hold the lease.
    pub single_machine: bool,
}

impl LeaseFacts<'_> {
    /// No other machine can own or write this machine's job definitions: no enrollment, no
    /// arbitration, a relay that never arbitrates, or the relay-granted (fenced) holder.
    fn sole_writer(&self) -> bool {
        use crate::daemon::supervisor_lease_role::Role;
        self.machine.is_none()
            || self.without_lease
            || matches!(self.role, None | Some(Role::Holder { fence: 1.. }))
    }
}

/// Why this daemon may not write a job definition, from its lease role.
pub(super) fn definition_refusal_now() -> Option<&'static str> {
    let pinning = ferryx_hub::cron_pin::current();
    let role = arbitrated_role();
    definition_refusal_for(&LeaseFacts {
        machine: pinning.machine.as_deref(),
        role: role.as_ref(),
        without_lease: relay_without_lease(),
        single_machine: single_machine_account(role.as_ref()),
    })
}

fn single_machine_account(role: Option<&crate::daemon::supervisor_lease_role::Role>) -> bool {
    let counted = lease_handle().map(|handle| handle.state().snapshot().account_machine_count);
    single_machine(counted, role)
}

/// Whether the relay last counted one machine in this account: the lease client's stored
/// count, or with no client yet (a boot that cannot reach the relay) a provisional role, which
/// that boot only takes for the last holder of a one-machine account.
pub(super) fn single_machine(
    counted: Option<Option<u32>>,
    role: Option<&crate::daemon::supervisor_lease_role::Role>,
) -> bool {
    match counted {
        Some(count) => count == Some(1),
        None => matches!(
            role,
            Some(crate::daemon::supervisor_lease_role::Role::Provisional)
        ),
    }
}

/// Only one machine writes job definitions, so no two copies fork: a refusal only where another
/// machine may hold the lease. The sole writer ([`LeaseFacts::sole_writer`]) writes; so does a
/// provisional or unconfirmed holder in an account the relay last counted as this one machine.
/// A standby never writes; an unconfirmed holder of a larger account waits for the relay.
pub(super) fn definition_refusal_for(facts: &LeaseFacts<'_>) -> Option<&'static str> {
    use crate::daemon::supervisor_lease_role::Role;
    if facts.sole_writer() {
        return None;
    }
    match facts.role {
        Some(Role::Holder { .. } | Role::Provisional) if facts.single_machine => None,
        Some(Role::Holder { .. } | Role::Provisional) => {
            Some(ferryx_hub::cron_pin::UNCONFIRMED_DEFINITION_REFUSAL)
        }
        _ => Some(ferryx_hub::cron_pin::STANDBY_DEFINITION_REFUSAL),
    }
}

/// Hold reason: a standby has not merged a fresh holder checkpoint since its hold was armed.
pub(super) const HOLD_FOR_CHECKPOINT: &str = "waiting for a fresh checkpoint from the lease \
     holder (a job may have been re-pinned away while this machine was offline)";
/// Hold reason: an unconfirmed holder waits for the relay's grant (or a fresh checkpoint).
pub(super) const HOLD_FOR_RELAY: &str =
    "waiting for the relay to confirm this machine's supervisor lease";

/// Why this machine's scheduler should wait before claiming: only where another machine may
/// have re-pinned one of its jobs away while it could not see it, and the hold has not been
/// lifted by a fresh holder checkpoint (`merged_fresh`). The sole writer and a provisional
/// holder (the last holder of an account with no other machine) never wait.
pub(super) fn claim_hold_for(facts: &LeaseFacts<'_>, merged_fresh: bool) -> Option<&'static str> {
    use crate::daemon::supervisor_lease_role::Role;
    if facts.sole_writer() || merged_fresh {
        return None;
    }
    match facts.role {
        Some(Role::Provisional) => None,
        Some(Role::Holder { .. }) => Some(HOLD_FOR_RELAY),
        _ => Some(HOLD_FOR_CHECKPOINT),
    }
}

/// Whether a checkpoint the holder created at `created` carries every definition change older
/// than one propagation window when merged at `now`.
pub(super) fn fresh_checkpoint(
    created: Option<std::time::SystemTime>,
    now: std::time::SystemTime,
) -> bool {
    created.is_some_and(|created| {
        now.duration_since(created).map_or(true, |age| {
            age <= ferryx_hub::cron_pin::DEFINITION_PROPAGATION
        })
    })
}

/// The claim hold of this daemon. The holder's definitions are current here for one
/// propagation window after the holder created the newest checkpoint merged here
/// (`current_at`). A hold starts when they are not current: at start, after a lost relay
/// session or a sleep longer than one window (`armed_at`), and when the last current
/// checkpoint ages past one window (pulls failing). It lasts at most
/// [`ferryx_hub::cron_pin::DEFINITION_PROPAGATION`]; then the machine runs its own jobs on
/// definitions that may be stale, and `hub status` says how stale.
#[derive(Debug, Clone, Copy)]
pub(super) struct HoldClock {
    armed_at: std::time::Instant,
    current_at: Option<std::time::Instant>,
}

/// What the scheduler does on a pass.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ClaimState {
    Claim,
    /// Claims nothing for at most the remaining time.
    Hold(&'static str, std::time::Duration),
    /// The hold timed out: claims on definitions that may be stale, current that long ago
    /// (`None`: never since the daemon started or woke).
    Stale(&'static str, Option<std::time::Duration>),
}

impl ClaimState {
    /// The `hub status` text of a stale state: why, and which double run it leaves possible.
    pub(super) fn stale_text(&self) -> Option<String> {
        let Self::Stale(reason, current) = self else {
            return None;
        };
        Some(match current {
            Some(age) => format!(
                "{reason}; the newest holder checkpoint merged here is {} min old, so a job \
                 re-pinned away from this machine within that time may also run on its new machine",
                age.as_secs() / 60
            ),
            None => format!(
                "{reason}; no current holder checkpoint was merged since this daemon started or \
                 woke, so a job re-pinned away from this machine meanwhile may also run on its \
                 new machine"
            ),
        })
    }
}

impl HoldClock {
    pub(super) fn armed(now: std::time::Instant) -> Self {
        Self {
            armed_at: now,
            current_at: None,
        }
    }

    /// The holder's definitions were current here at `at` (when it created the checkpoint).
    pub(super) fn mark_current(&mut self, at: std::time::Instant) {
        self.current_at = Some(self.current_at.map_or(at, |current| current.max(at)));
    }

    pub(super) fn rearm(&mut self, now: std::time::Instant) {
        *self = Self::armed(now);
    }

    pub(super) fn state(&self, facts: &LeaseFacts<'_>, now: std::time::Instant) -> ClaimState {
        let window = ferryx_hub::cron_pin::DEFINITION_PROPAGATION;
        let Some(reason) = claim_hold_for(facts, false) else {
            return ClaimState::Claim;
        };
        let start = match self.current_at {
            Some(at) if now < at + window => return ClaimState::Claim,
            Some(at) => (at + window).max(self.armed_at),
            None => self.armed_at,
        };
        match window.checked_sub(now.saturating_duration_since(start)) {
            Some(left) if !left.is_zero() => ClaimState::Hold(reason, left),
            _ => ClaimState::Stale(
                reason,
                self.current_at.map(|at| now.saturating_duration_since(at)),
            ),
        }
    }
}

static HOLD: BotSlot<Option<HoldClock>> = BotSlot::new();

fn with_hold<T>(f: impl FnOnce(&mut HoldClock) -> T) -> T {
    HOLD.with(|hold| f(hold.get_or_insert_with(|| HoldClock::armed(std::time::Instant::now()))))
}

/// Re-arms the claim hold (and wakes the scheduler) after this machine may have missed a
/// re-pin: a lost relay session or a sleep longer than one propagation window.
fn rearm_claim_hold(why: &str) {
    tracing::info!(
        why,
        "cron claim hold re-armed until the holder's definitions are current"
    );
    with_hold(|hold| hold.rearm(std::time::Instant::now()));
    ferryx_hub::schedule::poke_scheduler();
}

/// Whether the wall clock ran ahead of the monotonic one by more than one propagation window
/// between two passes: the machine slept (or its clock jumped) long enough to miss a re-pin.
pub(super) fn slept_past_propagation(mono: std::time::Duration, wall: std::time::Duration) -> bool {
    wall.saturating_sub(mono) > ferryx_hub::cron_pin::DEFINITION_PROPAGATION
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
    let Some(pool) = slot_get(&CRON_POOL) else {
        return;
    };
    let Some(stored) = crate::supervisor_checkpoint::shared().local() else {
        return;
    };
    if !stored.pulled {
        return;
    }
    let merged = MERGED_CHECKPOINT.get();
    // Already merged: a re-armed hold still lifts if that checkpoint is fresh enough.
    if let Some((_, created)) = merged.filter(|(id, _)| *id == stored.id) {
        lift_hold_if_fresh(created);
        return;
    }
    let Some(dir) = crate::supervisor_checkpoint::checkpoint_dir() else {
        return;
    };
    let archive = crate::supervisor_checkpoint::CheckpointStore::new(dir).path_of(&stored.id);
    let pinning = ferryx_hub::cron_pin::current();
    match ferryx_hub::cron_pin::merge_checkpoint(&pool, &archive, &pinning).await {
        Ok((changed, created)) => {
            MERGED_CHECKPOINT.set((stored.id, created));
            if changed > 0 {
                tracing::info!(changed, "the holder's cron job definitions were merged");
                ferryx_hub::schedule::poke_scheduler();
            }
            lift_hold_if_fresh(created);
        }
        Err(error) => tracing::warn!(%error, "the holder's cron job definitions were not merged"),
    }
}

/// Records that the holder's definitions were current here when it created the merged
/// checkpoint (at `created`), lifting the claim hold while that is within one window.
fn lift_hold_if_fresh(created: Option<std::time::SystemTime>) {
    let Some(created) = created.filter(|_| fresh_checkpoint(created, std::time::SystemTime::now()))
    else {
        return;
    };
    let age = std::time::SystemTime::now()
        .duration_since(created)
        .unwrap_or_default();
    let now = std::time::Instant::now();
    with_hold(|hold| hold.mark_current(now.checked_sub(age).unwrap_or(now)));
    ferryx_hub::schedule::poke_scheduler();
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
    slot_set(&CRON_POOL, None);
}

/// The runs of this daemon's hub, one set per thread under `cfg(test)`.
pub(super) fn cron_runs() -> &'static ferryx_hub::lifecycle::Runs {
    #[cfg(not(test))]
    {
        static RUNS: std::sync::LazyLock<ferryx_hub::lifecycle::Runs> =
            std::sync::LazyLock::new(Default::default);
        &RUNS
    }
    #[cfg(test)]
    {
        thread_local! {
            static RUNS: &'static ferryx_hub::lifecycle::Runs = Box::leak(Box::default());
        }
        RUNS.with(|runs| *runs)
    }
}

/// Held by a scheduler pass from its first claim until every claimed job has its run task, and by
/// [`end_cron`] and [`settle_cron`] while they end the scheduler: one aborted in between would
/// leave a claim that no task gives back. One per thread under `cfg(test)`, as [`cron_runs`].
fn claiming() -> &'static tokio::sync::Mutex<()> {
    #[cfg(not(test))]
    {
        static CLAIMING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
        &CLAIMING
    }
    #[cfg(test)]
    {
        thread_local! {
            static CLAIMING: &'static tokio::sync::Mutex<()> = Box::leak(Box::default());
        }
        CLAIMING.with(|claiming| *claiming)
    }
}

/// Ends cron with a hub that parks or switches its bot: the scheduler, the sockets and every run
/// still going, each told to its caller and recorded as interrupted. The caller closes the
/// database after it, where no later step of a run could be recorded.
pub(super) async fn end_cron() {
    let _claiming = claiming().lock().await;
    CRON_TASKS.abort_all();
    ferryx_hub::supervisor::core_agent::clear_for_jobs();
    cron_runs().end().await;
    if let Some((hub, _)) = slot_get(&SUPERVISOR_VIEW) {
        if let Err(error) = ferryx_hub::schedule::settle_ended_runs(&hub.pool).await {
            tracing::warn!(%error, "the cron runs of a closing hub were not recorded");
        }
    }
}

/// How long a handover's commit answer waits for [`settle_cron`]. The successor's request ends
/// after 10 s, and the vault may drain for 5 s of those at the same time.
const HANDOVER_CRON_WAIT: std::time::Duration = std::time::Duration::from_secs(2);

/// How long a daemon that ends waits for [`settle_cron`]: longer than a write waits for a busy
/// database (`ferryx_hub::storage::BUSY_TIMEOUT`, 10 s), and less than a successor waits for this
/// daemon's locks (15 s).
const EXIT_CRON_WAIT: std::time::Duration = std::time::Duration::from_secs(11);

type CronSettled = std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>;

/// Handover commit, its synchronous half: no job starts here any more, so every claim that has
/// not started is given back. A scheduler in the middle of a pass is left to
/// [`hand_over_cron`], which waits for the pass. Returns how many tasks were aborted.
pub(super) fn retire_cron() -> usize {
    cron_lanes().close();
    match claiming().try_lock() {
        Ok(_claiming) => CRON_TASKS.retire().unwrap_or(0),
        Err(_) => 0,
    }
}

/// Handover commit, its asynchronous half, which the commit answer waits for (at most
/// [`HANDOVER_CRON_WAIT`], counted from this call): when the successor's scheduler starts, the
/// occurrences this one claimed and did not start are due again. `exiting` is whether this daemon
/// ends with the commit. Work that takes longer goes on, and [`settle_cron_before_exit`] waits
/// for it.
pub(crate) fn hand_over_cron(exiting: bool) -> CronSettled {
    let pool = slot_get(&CRON_POOL).filter(|_| HUB_TASKS.is_retired());
    settle_cron(pool, exiting, HANDOVER_CRON_WAIT)
}

/// The last step before this process exits, whichever way it ends: gives back the claims that have
/// not started, then ends the started runs and records them as interrupted, so no row holds its
/// job until its lease runs out. Starts at once; the caller waits for the returned future, at most
/// [`EXIT_CRON_WAIT`] from this call.
pub(crate) fn settle_cron_before_exit() -> CronSettled {
    settle_cron(slot_get(&CRON_POOL), true, EXIT_CRON_WAIT)
}

/// Ends the scheduler on `pool` for good and runs [`settle_handed_over`]. A second call waits for
/// the first one's work.
fn settle_cron(
    pool: Option<ferryx_hub::goals::SqlitePool>,
    exiting: bool,
    wait: std::time::Duration,
) -> CronSettled {
    let Some(pool) = pool else {
        return Box::pin(std::future::ready(()));
    };
    let lanes = cron_lanes();
    lanes.close();
    let settling = ferryx_foundation::task::spawn(ferryx_hub::running_bot::carry(async move {
        let _claiming = claiming().lock().await;
        CRON_TASKS.retire();
        settle_handed_over(&pool, lanes, exiting).await;
    }));
    let deadline = tokio::time::Instant::now() + wait;
    Box::pin(async move {
        match tokio::time::timeout_at(deadline, settling).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => tracing::warn!(%error, "cron was not settled"),
            Err(_) => tracing::warn!(?wait, exiting, "cron did not settle in time"),
        }
    })
}

/// Waits until every claim that found its lane closed is given back. A started job goes on in a
/// daemon that keeps serving retained sessions, until that one exits too; a daemon that exits ends
/// it and records it as interrupted, where its row would hold the job until the lease runs out.
async fn settle_handed_over(
    pool: &ferryx_hub::goals::SqlitePool,
    lanes: &CronLanes,
    exiting: bool,
) {
    drop(lanes.waiting.write().await);
    if !exiting {
        return;
    }
    cron_runs().end().await;
    if let Err(error) = ferryx_hub::schedule::settle_ended_runs(pool).await {
        tracing::warn!(%error, "the cron runs of a retiring daemon were not recorded");
    }
}

/// Starts the scheduler and the cron sockets on `pool`, replacing the ones already running.
pub(super) fn start_cron(pool: ferryx_hub::goals::SqlitePool) {
    CRON_TASKS.abort_all();
    ferryx_hub::supervisor::core_agent::clear_for_jobs();
    cron_runs().open();
    slot_set(&CRON_POOL, Some(pool.clone()));
    // Cron posts on every lease role, so also where no generation runs.
    ferryx_hub::chat::posts::install_pool(pool.clone());
    #[cfg(unix)]
    for path in ferryx_hub::schedule::native_socket_paths(&home_dir()) {
        CRON_TASKS.track(&ferryx_foundation::task::spawn(
            ferryx_hub::running_bot::carry(ferryx_hub::lifecycle::serve_native_socket_with_retry(
                path,
                pool.clone(),
                cron_runs(),
                Default::default(),
            )),
        ));
    }
    CRON_TASKS.track(&ferryx_foundation::task::spawn(
        ferryx_hub::running_bot::carry(start_job_core(pool.clone())),
    ));
    CRON_TASKS.track(&ferryx_foundation::task::spawn(
        ferryx_hub::running_bot::carry(run_scheduler(pool)),
    ));
}

/// The pause between two tries of [`start_job_core`].
const JOB_CORE_RETRY: std::time::Duration = std::time::Duration::from_secs(60);

/// Starts the core this machine's agent jobs run on, on every lease role; until it is up those
/// jobs stay due.
async fn start_job_core(pool: ferryx_hub::goals::SqlitePool) {
    let bot = hosted_bot_or_default();
    let data_dir = ferryx_hub::supervisor_home::supervisor_home_in(&home_dir(), &bot);
    while let Err(error) = ferryx_hub::supervisor::core_agent::start_for_jobs(
        &pool,
        &data_dir,
        Some(Arc::new(super::orchestration::StoredAccounts)),
    )
    .await
    {
        tracing::warn!(%error, "the core of scheduled agent jobs did not start; trying again");
        tokio::time::sleep(JOB_CORE_RETRY).await;
    }
    ferryx_hub::schedule::poke_scheduler();
}

/// Tells the owner why an agent job did not run. The hub generation sends these lines too; those
/// of a standby go to the holder ([`forward_notices`]).
async fn send_held_notices(pool: &ferryx_hub::goals::SqlitePool) {
    let Some((hub, _)) = slot_get(&SUPERVISOR_VIEW) else {
        return;
    };
    let owner = hub.owner_session().storage_key();
    if let Err(error) = ferryx_hub::spend_guard::send_notices(pool, &owner).await {
        tracing::warn!(%error, "the reason a cron job did not run was not sent");
    }
}

/// Hands the lines this standby keeps for the owner to `holder`, which posts each once however
/// often it is offered. Returns whether some are left: the holder is out of reach, or older than
/// this observation.
async fn forward_notices(
    pool: &ferryx_hub::goals::SqlitePool,
    link: &holder_link::HolderLink,
    holder: &holder_link::Holder,
    hosts: &dyn holder_link::PairedHosts,
    account: &dyn holder_link::AccountGrants,
) -> ferryx_hub::Result<bool> {
    for (key, text) in ferryx_hub::spend_guard::waiting_notices(pool).await? {
        let notice = json!({ "kind": "ownerNotice", "key": key, "text": text });
        match link
            .forward(holder, hosts, account, holder_observe(notice))
            .await
        {
            Ok(answer) if answer["ok"] == true => {
                ferryx_hub::spend_guard::notice_sent(pool, &key).await?;
            }
            Ok(_) => return Ok(true),
            Err(error) => {
                tracing::debug!(code = %error.code, "the holder did not take an owner notice");
                return Ok(true);
            }
        }
    }
    Ok(false)
}

/// Forwards the waiting lines of a standby until the holder has them all, then never returns.
async fn keep_forwarding_notices(pool: &ferryx_hub::goals::SqlitePool) {
    while let Some(holder) = current_holder() {
        let hosts = holder_link::DaemonPairedHosts(DaemonClient::new());
        let left = forward_notices(
            pool,
            &holder_link::LINK,
            &holder,
            &hosts,
            &holder_link::AccountService,
        )
        .await
        .unwrap_or_else(|error| {
            tracing::warn!(%error, "the owner notices of this standby were not read");
            true
        });
        if !left {
            break;
        }
        tokio::time::sleep(UNSETTLED_RECHECK).await;
    }
    std::future::pending().await
}

async fn run_scheduler(pool: ferryx_hub::goals::SqlitePool) {
    let lanes = cron_lanes();
    if let Err(error) = ferryx_hub::schedule::restore_unstarted_claims(&pool).await {
        tracing::warn!(%error, "unstarted cron claims of an earlier scheduler were not given back");
    }
    // The relay's no-lease answer of an earlier boot holds until this boot's relay answers.
    if let Ok(stored) = ferryx_hub::cron_pin::relay_lease_answer(&pool).await {
        let current = RELAY_LEASE.load(std::sync::atomic::Ordering::SeqCst);
        RELAY_LEASE.store(
            seeded_relay_lease(current, stored),
            std::sync::atomic::Ordering::SeqCst,
        );
    }
    let mut remembered = RELAY_LEASE_UNKNOWN;
    let mut last_pass = (std::time::Instant::now(), std::time::SystemTime::now());
    loop {
        let pinning = ferryx_hub::cron_pin::current();
        // Subscribed before the role is read, so a role change from here on wakes the loop.
        let mut roles = lease_handle().map(|handle| handle.subscribe());
        let role = arbitrated_role();
        let relay_lease = RELAY_LEASE.load(std::sync::atomic::Ordering::SeqCst);
        if relay_lease != RELAY_LEASE_UNKNOWN && relay_lease != remembered {
            let capable = relay_lease == RELAY_LEASE_CAPABLE;
            if ferryx_hub::cron_pin::remember_relay_lease(&pool, capable)
                .await
                .is_ok()
            {
                remembered = relay_lease;
            }
        }
        let now = (std::time::Instant::now(), std::time::SystemTime::now());
        let wall = now.1.duration_since(last_pass.1).unwrap_or_default();
        if slept_past_propagation(now.0.saturating_duration_since(last_pass.0), wall) {
            rearm_claim_hold("this machine slept or its clock jumped");
            refresh_definitions();
        }
        last_pass = now;
        let facts = LeaseFacts {
            machine: pinning.machine.as_deref(),
            role: role.as_ref(),
            without_lease: relay_lease == RELAY_LEASE_UNSUPPORTED,
            single_machine: single_machine_account(role.as_ref()),
        };
        let unsettled =
            settle_unpinned_for(&pool, &pinning, role.as_ref(), facts.without_lease).await;
        let state = with_hold(|hold| hold.state(&facts, now.0));
        let hold = match state {
            ClaimState::Hold(reason, _) => Some(reason),
            ClaimState::Claim | ClaimState::Stale(..) => None,
        };
        ferryx_hub::cron_pin::set_claim_hold(hold);
        ferryx_hub::cron_pin::set_definitions_stale(state.stale_text());
        let wait = if let ClaimState::Hold(_, left) = state {
            // A fresh merge, the relay's answer and a role change each wake the loop sooner.
            left.min(UNSETTLED_RECHECK)
        } else {
            match run_pass(&pool, &pinning, lanes).await {
                Some(_started) => ferryx_hub::schedule::next_wait_now_as(&pool, &pinning)
                    .await
                    .unwrap_or(std::time::Duration::from_secs(60 * 60)),
                // Stopped by the owner (`hub start` wakes the scheduler) or handed over.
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
            () = keep_forwarding_notices(&pool) => {}
        }
    }
}

/// Maximum duration a claimed cron job waits for a busy execution lane before settling as
/// `'skipped'` (`claimed_at`-anchored 10-minute window).
const BUSY_RETRY_WINDOW: std::time::Duration =
    std::time::Duration::from_secs(ferryx_hub::schedule::BUSY_RETRY_WINDOW_SECS as u64);

/// Parses a `ClaimedJob.occurrence` RFC3339 timestamp into `SystemTime`, falling back to
/// `fallback` when absent or malformed.
fn claimed_occurrence_time(
    occurrence: Option<&str>,
    fallback: std::time::SystemTime,
) -> std::time::SystemTime {
    occurrence
        .and_then(|raw| {
            time::OffsetDateTime::parse(raw, &time::format_description::well_known::Rfc3339).ok()
        })
        .map(std::time::SystemTime::from)
        .unwrap_or(fallback)
}

/// Records the end of a claim that did not start, again and again until the database takes it: one
/// that stays busy must not keep the job from its next run while this process lives. Ends with
/// the database; the claim's row then still says that it never started, and the next scheduler
/// gives it back.
async fn record_unstarted_claim<T, E, F>(
    pool: &ferryx_hub::goals::SqlitePool,
    job: &ferryx_hub::schedule::ClaimedJob,
    record: impl Fn() -> F,
) where
    E: std::fmt::Display,
    F: std::future::Future<Output = Result<T, E>>,
{
    let mut warned = false;
    while let Err(error) = record().await {
        if !warned {
            tracing::warn!(
                %error,
                job_id = %job.id,
                run_id = %job.run_id,
                "an unstarted cron claim was not settled; trying again"
            );
            warned = true;
        }
        if pool.is_closed() {
            return;
        }
        tokio::time::sleep(CLAIM_RECORD_RETRY).await;
    }
}

/// The pause between two tries of [`record_unstarted_claim`]; each waits for a busy database
/// itself.
const CLAIM_RECORD_RETRY: std::time::Duration = std::time::Duration::from_secs(1);

/// One scheduler pass: claims the due jobs `pinning` owns and starts each on its lane. Returns
/// the started runs, `None` when the owner stopped the hub or a handover gave it to the successor
/// (nothing is claimed).
pub(super) async fn run_pass(
    pool: &ferryx_hub::goals::SqlitePool,
    pinning: &ferryx_hub::cron_pin::Pinning,
    lanes: &CronLanes,
) -> Option<Vec<tokio::task::JoinHandle<()>>> {
    run_pass_with_window(pool, pinning, lanes, BUSY_RETRY_WINDOW).await
}

pub(super) async fn run_pass_with_window(
    pool: &ferryx_hub::goals::SqlitePool,
    pinning: &ferryx_hub::cron_pin::Pinning,
    lanes: &CronLanes,
    busy_window: std::time::Duration,
) -> Option<Vec<tokio::task::JoinHandle<()>>> {
    let _claiming = claiming().lock().await;
    if handed_over() {
        return None;
    }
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
        let waiting = Arc::clone(&lanes.waiting).read_owned().await;
        let pool = pool.clone();
        let claimed_at = tokio::time::Instant::now();
        let claimed_wall = std::time::SystemTime::now();
        let original_occurrence = claimed_occurrence_time(job.occurrence.as_deref(), claimed_wall);
        started.push(cron_runs().start(|ended| {
            ferryx_hub::running_bot::carry(async move {
                let ended = ended.wait();
                tokio::pin!(ended);
                let deadline = claimed_at + busy_window;
                let permit = tokio::select! {
                    biased;
                    () = &mut ended => None,
                    acquired = lane.acquire_owned() => acquired.ok(),
                    () = tokio::time::sleep_until(deadline) => {
                        let reason = format!(
                            "cron lane remained busy past {}s retry window",
                            busy_window.as_secs()
                        );
                        record_unstarted_claim(&pool, &job, || {
                            ferryx_hub::schedule::settle_busy_skipped_run(
                                &pool,
                                &job.id,
                                &job.run_id,
                                &reason,
                                std::time::SystemTime::now().into(),
                            )
                        })
                        .await;
                        return;
                    }
                };
                let starts = match &permit {
                    None => false,
                    Some(_) => match ferryx_hub::schedule::start_claim(&pool, &job.run_id).await {
                        // The hub may have ended the run during that write.
                        Ok(true) => tokio::select! {
                            biased;
                            () = &mut ended => false,
                            () = std::future::ready(()) => true,
                        },
                        // Under the owner's stop. The claim may also have been given back
                        // meanwhile; the rollback leaves such a row alone.
                        Ok(false) => false,
                        Err(error) => {
                            tracing::warn!(%error, job_id = %job.id, "cron job was not started");
                            false
                        }
                    },
                };
                // The hub ended the run, a handover closed the lane, the owner stopped everything
                // or the start was not recorded: the occurrence is kept for the next start.
                if !starts {
                    record_unstarted_claim(&pool, &job, || {
                        ferryx_hub::schedule::rollback_unstarted_claim(
                            &pool,
                            &job.id,
                            &job.run_id,
                            original_occurrence.into(),
                        )
                    })
                    .await;
                    return;
                }
                drop(waiting);
                let job_id = job.id.clone();
                let exec = async move {
                    match ferryx_hub::schedule::execute_claimed_now(&pool, job).await {
                        Ok(Some(item)) => {
                            let error = post_cron_delivery(&item).await;
                            if let Err(error) = ferryx_hub::schedule::remember_delivery(
                                &pool,
                                &item.job_id,
                                error.as_deref(),
                            )
                            .await
                            {
                                tracing::warn!(
                                    %error,
                                    job_id = %item.job_id,
                                    "cron delivery was not recorded"
                                );
                            }
                        }
                        Ok(None) => send_held_notices(&pool).await,
                        Err(error) => {
                            tracing::warn!(%error, job_id = %job_id, "cron job execution failed");
                        }
                    }
                };
                tokio::select! {
                    () = exec => {}
                    () = &mut ended => {}
                }
            })
        }));
    }
    Some(started)
}

#[cfg(test)]
mod notice_tests {
    use super::holder_link::tests::{holder, host, FakeAccount, FakeHosts};
    use super::*;

    /// A line stays until the holder took it, and is offered to it no more after that.
    #[tokio::test]
    async fn a_standby_offers_its_lines_until_the_holder_has_them() {
        let pool = ferryx_hub::storage::memory().await.unwrap();
        ferryx_hub::spend_guard::tell_job_held(&pool, "digest", "over the limit")
            .await
            .unwrap();
        let link = holder_link::HolderLink::new();
        let hosts = FakeHosts::default();
        hosts.hosts.lock().push(host(
            "mach-b",
            crate::paired_host::inventory::AuthStatus::Paired,
        ));
        hosts
            .refuse_sends
            .store(1, std::sync::atomic::Ordering::SeqCst);
        let account = FakeAccount {
            session: false,
            grants: parking_lot::Mutex::new(Vec::new()),
        };
        for left in [true, false, false] {
            let forwarded = forward_notices(&pool, &link, &holder(), &hosts, &account).await;
            assert_eq!(forwarded.unwrap(), left);
            let waiting = ferryx_hub::spend_guard::waiting_notices(&pool)
                .await
                .unwrap();
            assert_eq!(!waiting.is_empty(), left);
        }
        assert_eq!(hosts.sent.lock().len(), 1);
    }
}

#[cfg(test)]
mod busy_retry_tests {
    use super::*;
    use ferryx_hub::cron_pin::Pinning;

    fn insert_due_job(path: &std::path::Path, id: &str, machine: &str) {
        let conn = rusqlite::Connection::open(path).unwrap();
        conn.busy_timeout(ferryx_hub::storage::BUSY_TIMEOUT)
            .unwrap();
        conn.execute(
            "INSERT INTO scheduled_jobs(id, expression, payload_json, enabled, next_run_at, delivery_json, machine_id) \
             VALUES(?1, 'every 1h', '{\"script\":\"exit 0\",\"no_agent\":true}', 1, \
                    strftime('%Y-%m-%dT%H:%M:%SZ', 'now', '-1 second'), '[]', ?2)",
            rusqlite::params![id, machine],
        )
        .unwrap();
    }

    fn run_status_of(path: &std::path::Path, job_id: &str) -> String {
        let conn = rusqlite::Connection::open(path).unwrap();
        conn.busy_timeout(ferryx_hub::storage::BUSY_TIMEOUT)
            .unwrap();
        conn.query_row(
            "SELECT status FROM cron_runs WHERE job_id = ?1 ORDER BY started_at DESC LIMIT 1",
            [job_id],
            |row| row.get(0),
        )
        .unwrap()
    }

    fn next_run_of(path: &std::path::Path, job_id: &str) -> Option<String> {
        let conn = rusqlite::Connection::open(path).unwrap();
        conn.busy_timeout(ferryx_hub::storage::BUSY_TIMEOUT)
            .unwrap();
        conn.query_row(
            "SELECT next_run_at FROM scheduled_jobs WHERE id = ?1",
            [job_id],
            |row| row.get(0),
        )
        .unwrap()
    }

    /// The row of a run this process started for the job `started`.
    fn insert_started_run(path: &std::path::Path) {
        rusqlite::Connection::open(path)
            .unwrap()
            .execute(
                "INSERT INTO cron_runs(id, job_id, status, started_at, owner_pid) \
                 VALUES('started', 'started', 'running', '2026-12-26T00:00:00Z', ?1)",
                [std::process::id()],
            )
            .unwrap();
    }

    /// Runs `test` on a thread of its own: a commit or an exit ends the cron of its thread for
    /// good.
    fn on_own_thread<F: std::future::Future<Output = ()>>(
        test: impl FnOnce() -> F + Send + 'static,
    ) {
        std::thread::spawn(move || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(test());
        })
        .join()
        .unwrap();
    }

    /// Retires a drained daemon and returns the statuses of `jobs` at the moment it exits.
    async fn statuses_at_exit(path: &std::path::Path, jobs: &[&'static str]) -> Vec<String> {
        let runtime_dir = tempfile::tempdir().unwrap();
        let manager =
            crate::daemon::handover::HandoverManager::new(runtime_dir.path().join("daemon.sock"));
        let (exited, exit) = tokio::sync::oneshot::channel();
        let exited = std::sync::Mutex::new(Some(exited));
        let (path, jobs) = (path.to_owned(), jobs.to_vec());
        manager.set_retirement_action(move || {
            if let Some(exited) = exited.lock().unwrap().take() {
                let statuses = jobs.iter().map(|job| run_status_of(&path, job)).collect();
                let _ = exited.send(statuses);
            }
        });
        manager.retire();
        tokio::time::timeout(std::time::Duration::from_secs(30), exit)
            .await
            .expect("the drained daemon exits")
            .unwrap()
    }

    fn one_job_lanes() -> CronLanes {
        CronLanes {
            fast: Arc::new(tokio::sync::Semaphore::new(1)),
            slow: Arc::new(tokio::sync::Semaphore::new(1)),
            waiting: Arc::default(),
        }
    }

    /// Cron starts before the supervisor core, on a standby too.
    #[tokio::test]
    async fn a_pass_leaves_an_agent_job_due_while_no_core_is_up() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hub.sqlite");
        let pool = ferryx_hub::storage::connect(&path).await.unwrap();
        insert_due_job(&path, "agent", "mach-a");
        rusqlite::Connection::open(&path)
            .unwrap()
            .execute(
                "UPDATE scheduled_jobs SET payload_json = '{\"prompt\":\"report\"}'",
                [],
            )
            .unwrap();
        let due = next_run_of(&path, "agent");
        cron_runs().open();
        let pinning = Pinning::of(Some("mach-a"));
        let bot = ferryx_hub::running_bot::BotScope::open(Default::default(), None);
        let started = bot
            .scope(run_pass(&pool, &pinning, &CronLanes::default()))
            .await
            .unwrap();
        assert!(started.is_empty());
        assert_eq!(next_run_of(&path, "agent"), due);
    }

    /// A started job is no longer an unstarted claim, so an interruption never runs it twice.
    #[tokio::test]
    async fn a_job_that_got_its_lane_is_recorded_as_started() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hub.sqlite");
        let pool = ferryx_hub::storage::connect(&path).await.unwrap();
        insert_due_job(&path, "started", "mach-a");
        let unstarted = || -> Option<String> {
            rusqlite::Connection::open(&path)
                .unwrap()
                .query_row(
                    "SELECT unstarted_occurrence FROM cron_runs WHERE job_id = 'started'",
                    [],
                    |row| row.get(0),
                )
                .unwrap()
        };
        let due = next_run_of(&path, "started");

        let lanes = one_job_lanes();
        let held = Arc::clone(&lanes.fast).acquire_owned().await.unwrap();
        cron_runs().open();
        let pinning = Pinning::of(Some("mach-a"));
        let started = run_pass(&pool, &pinning, &lanes).await.unwrap();
        assert_eq!(unstarted(), due, "waiting for its lane");

        drop(held);
        for task in started {
            task.await.unwrap();
        }
        assert_eq!(unstarted(), None);
    }

    /// A database that refuses the write at first does not leave the claim behind.
    #[tokio::test]
    async fn the_end_of_an_unstarted_claim_is_recorded_after_failed_tries() {
        let dir = tempfile::tempdir().unwrap();
        let pool = ferryx_hub::storage::connect(&dir.path().join("hub.sqlite"))
            .await
            .unwrap();
        let job = ferryx_hub::schedule::ClaimedJob {
            id: "job".to_owned(),
            occurrence: None,
            run_id: "run".to_owned(),
        };
        let tries = std::cell::Cell::new(0);
        // Only the pause between two tries waits here, so the clock may jump over it.
        tokio::time::pause();
        record_unstarted_claim(&pool, &job, || {
            tries.set(tries.get() + 1);
            std::future::ready(if tries.get() < 3 {
                Err("database is locked")
            } else {
                Ok(())
            })
        })
        .await;
        assert_eq!(tries.get(), 3);
    }

    #[tokio::test]
    async fn closed_lane_semaphore_rolls_back_unstarted_claim() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hub.sqlite");
        let pool = ferryx_hub::storage::connect(&path).await.unwrap();
        insert_due_job(&path, "rb-lane", "mach-a");

        let lanes = CronLanes::default();
        lanes.fast.close();
        cron_runs().open();
        let started = run_pass_with_window(
            &pool,
            &Pinning::of(Some("mach-a")),
            &lanes,
            std::time::Duration::from_secs(10),
        )
        .await
        .unwrap();
        assert_eq!(started.len(), 1);
        for task in started {
            task.await.unwrap();
        }

        assert_eq!(run_status_of(&path, "rb-lane"), "rolled_back");
        assert!(
            next_run_of(&path, "rb-lane").is_some(),
            "occurrence restored on rollback"
        );
    }

    /// A hub that parks or switches its bot while a claimed job still waits for its lane keeps
    /// the job's occurrence: nothing ran, so nothing failed.
    #[tokio::test]
    async fn a_hub_that_ends_rolls_back_a_claim_still_waiting_for_its_lane() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hub.sqlite");
        let pool = ferryx_hub::storage::connect(&path).await.unwrap();
        insert_due_job(&path, "wait-lane", "mach-a");
        let due = next_run_of(&path, "wait-lane");

        let lanes = one_job_lanes();
        let _held = Arc::clone(&lanes.fast).acquire_owned().await.unwrap();
        cron_runs().open();
        let started = run_pass_with_window(
            &pool,
            &Pinning::of(Some("mach-a")),
            &lanes,
            BUSY_RETRY_WINDOW,
        )
        .await
        .unwrap();
        assert_eq!(started.len(), 1);
        assert_eq!(next_run_of(&path, "wait-lane"), None, "claimed");

        cron_runs().end().await;
        for task in started {
            task.await.unwrap();
        }
        ferryx_hub::schedule::settle_ended_runs(&pool)
            .await
            .unwrap();

        assert_eq!(run_status_of(&path, "wait-lane"), "rolled_back");
        let at = |raw: Option<String>| {
            claimed_occurrence_time(raw.as_deref(), std::time::SystemTime::UNIX_EPOCH)
        };
        assert_eq!(
            at(next_run_of(&path, "wait-lane")),
            at(due),
            "the occurrence that never ran is still due"
        );
    }

    /// A job that waits for its lane while the owner stops everything does not start when the lane
    /// is free, and stays due.
    #[tokio::test]
    async fn a_claim_that_waited_for_its_lane_does_not_start_under_a_stop() {
        use ferryx_hub::supervisor::owner_commands::{resume, stop_all};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hub.sqlite");
        let pool = ferryx_hub::storage::connect(&path).await.unwrap();
        insert_due_job(&path, "waits", "mach-a");
        let lanes = one_job_lanes();
        let held = Arc::clone(&lanes.fast).acquire_owned().await.unwrap();
        cron_runs().open();
        let pinning = Pinning::of(Some("mach-a"));
        let started = run_pass(&pool, &pinning, &lanes).await.unwrap();
        assert_eq!(started.len(), 1);

        stop_all(&pool).await.unwrap();
        drop(held);
        for run in started {
            run.await.unwrap();
        }
        assert_eq!(run_status_of(&path, "waits"), "rolled_back");
        assert!(next_run_of(&path, "waits").is_some(), "still due");

        assert!(resume(&pool).await.unwrap());
        for run in run_pass(&pool, &pinning, &lanes).await.unwrap() {
            run.await.unwrap();
        }
        assert_eq!(run_status_of(&path, "waits"), "succeeded");
    }

    /// A hub that ends in the middle of a pass lets it start its claims, so each is given back.
    #[tokio::test]
    async fn a_hub_that_ends_during_a_pass_rolls_back_its_claims() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hub.sqlite");
        let pool = ferryx_hub::storage::connect(&path).await.unwrap();
        insert_due_job(&path, "mid-pass", "mach-a");

        let lanes = one_job_lanes();
        let _held = Arc::clone(&lanes.fast).acquire_owned().await.unwrap();
        cron_runs().open();
        // The pass cannot claim while another connection writes.
        let writer = rusqlite::Connection::open(&path).unwrap();
        writer.execute_batch("BEGIN IMMEDIATE").unwrap();
        let mut pass = Box::pin(async move {
            let pinning = Pinning::of(Some("mach-a"));
            run_pass_with_window(&pool, &pinning, &lanes, BUSY_RETRY_WINDOW).await
        });
        let under_way = std::future::poll_fn(|cx| {
            std::task::Poll::Ready(std::future::Future::poll(pass.as_mut(), cx).is_pending())
        })
        .await;
        assert!(under_way);
        CRON_TASKS.track(&ferryx_foundation::task::spawn(pass));

        // `end_cron` is polled first, so the hub ends before the pass can claim.
        let release = async {
            writer.execute_batch("COMMIT").unwrap();
        };
        tokio::join!(end_cron(), release);

        assert_eq!(run_status_of(&path, "mid-pass"), "rolled_back");
        assert!(
            next_run_of(&path, "mid-pass").is_some(),
            "the occurrence that never ran is still due"
        );
    }

    /// A handover gives back the claim that waits for its lane, for the successor to run, and
    /// leaves a started run alone unless this daemon ends with it.
    #[tokio::test]
    async fn a_handover_gives_back_a_waiting_claim_and_ends_started_runs_only_on_exit() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hub.sqlite");
        let pool = ferryx_hub::storage::connect(&path).await.unwrap();
        insert_due_job(&path, "handed-over", "mach-a");
        let due = next_run_of(&path, "handed-over");

        let lanes = one_job_lanes();
        let _held = Arc::clone(&lanes.fast).acquire_owned().await.unwrap();
        cron_runs().open();
        let pinning = Pinning::of(Some("mach-a"));
        let started = run_pass(&pool, &pinning, &lanes).await.unwrap();
        assert_eq!(started.len(), 1);
        insert_started_run(&path);
        let running = cron_runs().start(|ended| ended.wait());

        lanes.close();
        settle_handed_over(&pool, &lanes, false).await;
        assert_eq!(run_status_of(&path, "handed-over"), "rolled_back");
        let at = |raw: Option<String>| {
            claimed_occurrence_time(raw.as_deref(), std::time::SystemTime::UNIX_EPOCH)
        };
        assert_eq!(at(next_run_of(&path, "handed-over")), at(due));
        assert!(
            !running.is_finished(),
            "the daemon goes on, so does its run"
        );
        assert_eq!(run_status_of(&path, "started"), "running");

        settle_handed_over(&pool, &lanes, true).await;
        running.await.unwrap();
        assert_eq!(run_status_of(&path, "started"), "failed");
        assert_eq!(run_status_of(&path, "handed-over"), "rolled_back");

        // The successor claims the occurrence once.
        let claim = || ferryx_hub::schedule::claim_due_now_as(&pool, &pinning);
        assert_eq!(claim().await.unwrap().len(), 1);
        assert_eq!(claim().await.unwrap().len(), 0);
    }

    /// A daemon that drains after its commit lets a started job go on, and records it once the
    /// last retained session is gone and the process exits.
    #[test]
    fn a_draining_daemon_records_its_started_runs_before_it_exits() {
        on_own_thread(|| async {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("hub.sqlite");
            let pool = ferryx_hub::storage::connect(&path).await.unwrap();
            insert_started_run(&path);
            slot_set(&CRON_POOL, Some(pool));
            cron_runs().open();
            let running = cron_runs().start(|ended| ended.wait());

            HUB_TASKS.retire();
            hand_over_cron(false).await;
            assert!(!running.is_finished());
            assert_eq!(run_status_of(&path, "started"), "running");

            assert_eq!(statuses_at_exit(&path, &["started"]).await, ["failed"]);
            running.await.unwrap();
        });
    }

    /// A database that stays busy past the commit answer does not cost the claim its occurrence:
    /// the daemon exits only after the claim is given back.
    #[test]
    fn a_daemon_exits_only_after_a_slow_rollback_of_its_claims() {
        on_own_thread(|| async {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("hub.sqlite");
            let pool = ferryx_hub::storage::connect(&path).await.unwrap();
            insert_due_job(&path, "slow-rollback", "mach-a");
            slot_set(&CRON_POOL, Some(pool.clone()));
            cron_runs().open();
            let _held = Arc::clone(&cron_lanes().fast)
                .acquire_many_owned(8)
                .await
                .unwrap();
            let pinning = Pinning::of(Some("mach-a"));
            let started = run_pass(&pool, &pinning, cron_lanes()).await.unwrap();
            assert_eq!(started.len(), 1);

            let writer = rusqlite::Connection::open(&path).unwrap();
            writer.execute_batch("BEGIN IMMEDIATE").unwrap();
            HUB_TASKS.retire();
            // Nothing but the wait of the commit answer can end here, so its clock may jump.
            tokio::time::pause();
            hand_over_cron(true).await;
            tokio::time::resume();
            assert_eq!(run_status_of(&path, "slow-rollback"), "running");

            let release = async { writer.execute_batch("COMMIT").unwrap() };
            let (statuses, ()) = tokio::join!(statuses_at_exit(&path, &["slow-rollback"]), release);
            assert_eq!(statuses, ["rolled_back"]);
            assert!(next_run_of(&path, "slow-rollback").is_some());
        });
    }

    /// The commit request itself settles cron before it is answered: the successor's scheduler
    /// starts on that answer.
    #[cfg(unix)]
    #[test]
    fn a_commit_is_answered_after_its_cron_claims_are_settled() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

        on_own_thread(|| async {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("hub.sqlite");
            let pool = ferryx_hub::storage::connect(&path).await.unwrap();
            insert_due_job(&path, "committed", "mach-a");
            insert_started_run(&path);
            slot_set(&CRON_POOL, Some(pool.clone()));
            cron_runs().open();
            let running = cron_runs().start(|ended| ended.wait());
            let _held = Arc::clone(&cron_lanes().fast)
                .acquire_many_owned(8)
                .await
                .unwrap();
            let pinning = Pinning::of(Some("mach-a"));
            let started = run_pass(&pool, &pinning, cron_lanes()).await.unwrap();
            assert_eq!(started.len(), 1);

            let server = Arc::new(DaemonServer::new_with_paths(
                Some(dir.path().join("config.json")),
                Some(dir.path().join("auth.json")),
            ));
            let manager = &server.handover_manager;
            manager.force_prepared_for_test(dir.path().join("legacy.sock"));
            manager.set_retirement_action(|| {});
            // The commit callback runs on a worker, where it cannot reach this thread's hub.
            HUB_TASKS.retire();

            let (client, daemon) = tokio::io::duplex(64 * 1024);
            let serving = tokio::spawn(Arc::clone(&server).handle_client(daemon));
            let (answers, mut requests) = tokio::io::split(client);
            let commit = DaemonRequest::CommitHandover {
                legacy_socket_path: None,
            };
            let mut line = serde_json::to_string(&commit).unwrap();
            line.push('\n');
            requests.write_all(line.as_bytes()).await.unwrap();
            let mut answer = String::new();
            tokio::io::BufReader::new(answers)
                .read_line(&mut answer)
                .await
                .unwrap();

            assert_eq!(run_status_of(&path, "committed"), "rolled_back");
            assert_eq!(run_status_of(&path, "started"), "failed");
            let answer: DaemonResponse = serde_json::from_str(answer.trim()).unwrap();
            assert!(matches!(answer, DaemonResponse::CommitHandoverOk));
            running.await.unwrap();
            serving.abort();
        });
    }

    #[tokio::test]
    async fn a_scheduler_claims_nothing_after_a_handover() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hub.sqlite");
        let pool = ferryx_hub::storage::connect(&path).await.unwrap();
        insert_due_job(&path, "successors", "mach-a");
        let due = next_run_of(&path, "successors");
        let pinning = Pinning::of(Some("mach-a"));

        cron_runs().open();
        TEST_HANDED_OVER.with(|slot| slot.set(true));
        let started = run_pass(&pool, &pinning, &CronLanes::default()).await;
        TEST_HANDED_OVER.with(|slot| slot.set(false));

        assert!(started.is_none());
        assert_eq!(next_run_of(&path, "successors"), due);
    }

    /// A pass whose claims land after the commit starts none of them.
    #[tokio::test]
    async fn a_handover_during_a_pass_gives_back_its_claims() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hub.sqlite");
        let pool = ferryx_hub::storage::connect(&path).await.unwrap();
        insert_due_job(&path, "mid-handover", "mach-a");

        let lanes = CronLanes::default();
        cron_runs().open();
        // The pass cannot claim while another connection writes.
        let writer = rusqlite::Connection::open(&path).unwrap();
        writer.execute_batch("BEGIN IMMEDIATE").unwrap();
        let pinning = Pinning::of(Some("mach-a"));
        let mut pass = Box::pin(run_pass(&pool, &pinning, &lanes));
        let under_way = std::future::poll_fn(|cx| {
            std::task::Poll::Ready(std::future::Future::poll(pass.as_mut(), cx).is_pending())
        })
        .await;
        assert!(under_way);

        lanes.close();
        writer.execute_batch("COMMIT").unwrap();
        assert_eq!(pass.await.unwrap().len(), 1);
        settle_handed_over(&pool, &lanes, false).await;

        assert_eq!(run_status_of(&path, "mid-handover"), "rolled_back");
        assert!(
            next_run_of(&path, "mid-handover").is_some(),
            "the occurrence that never ran is due for the successor"
        );
    }

    #[tokio::test]
    async fn saturated_lane_settles_busy_skipped_after_claimed_at_window() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hub.sqlite");
        let pool = ferryx_hub::storage::connect(&path).await.unwrap();
        insert_due_job(&path, "busy-lane", "mach-a");

        let lanes = one_job_lanes();
        let _held = Arc::clone(&lanes.fast).acquire_owned().await.unwrap();
        cron_runs().open();
        let started = run_pass_with_window(
            &pool,
            &Pinning::of(Some("mach-a")),
            &lanes,
            std::time::Duration::from_millis(40),
        )
        .await
        .unwrap();
        assert_eq!(started.len(), 1);
        for task in started {
            task.await.unwrap();
        }

        assert_eq!(run_status_of(&path, "busy-lane"), "skipped");
        assert!(
            next_run_of(&path, "busy-lane").is_some(),
            "rescheduled to next future occurrence"
        );
    }
}
