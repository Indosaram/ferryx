use super::*;
use ferryx_hub::supervisor::request::RequestFailure;

/// Serializes opening and parking the hub.
pub static HUB_TRANSITION: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Whether the hub is parked: `start` ran, but nothing (login PATH, database, publisher, lease
/// client) is open until `hub start` or a supervisor surface needs it.
pub fn hub_parked() -> bool {
    slot_get(&SUPERVISOR_VIEW).is_none()
        && slot_get(&HUB_INPUTS).is_some()
        && !HUB_TASKS.is_retired()
        && hosted_state().bot().is_some()
}

/// How long a parked hub whose open failed is left alone before a supervisor surface (a GUI
/// poll) tries to open it again. An explicit `hub start` retries at once.
pub const OPEN_RETRY_AFTER: std::time::Duration = std::time::Duration::from_secs(30);

/// Opens a parked hub the way a daemon start opens it (still stopped), for a supervisor
/// surface. A no-op when the hub is open, was handed over, or `start` never ran, and within
/// [`OPEN_RETRY_AFTER`] of a failed open.
pub async fn ensure_open() {
    ensure_open_with(false, open_hub).await;
}

/// [`ensure_open`] for explicit user-initiated writes and `hub start`: retries a failed open at once.
pub async fn ensure_open_now() {
    ensure_open_with(true, open_hub).await;
}

/// [`ensure_open`] through `open`. The parked check is repeated under [`HUB_TRANSITION`], so a
/// caller that waited behind the boot decision or another open finds the hub open and opens
/// nothing.
pub async fn ensure_open_with<O, F>(retry_now: bool, open: O)
where
    O: FnOnce(Arc<dyn HubDaemonHost>, HubConfig) -> F,
    F: std::future::Future<Output = Result<(), String>>,
{
    if !hub_parked() {
        return;
    }
    if !retry_now && slot_get(&OPEN_FAILED_AT).is_some_and(|at| at.elapsed() < OPEN_RETRY_AFTER) {
        return;
    }
    let _transition = HUB_TRANSITION.lock().await;
    if !admitted_is_hosted() {
        return;
    }
    let Some(inputs) = slot_get(&HUB_INPUTS).filter(|_| hub_parked()) else {
        return;
    };
    let _ = note_open(open(inputs.server, inputs.config).await);
}

/// Records how an open of the hub ended (see [`OPEN_FAILED_AT`]) and passes the result on.
pub fn note_open(opened: Result<(), String>) -> Result<(), String> {
    match &opened {
        Ok(()) => slot_set(&OPEN_FAILED_AT, None),
        Err(error) => {
            tracing::warn!(%error, "the hub did not open; it stays parked");
            slot_set(&OPEN_FAILED_AT, Some(tokio::time::Instant::now()));
        }
    }
    opened
}

/// Parks the hub after `hub stop`: the lease client, its followers and the checkpoint
/// publisher end, running cron jobs are ended and recorded, and the database closes, so only the control listener stays. The hub stays
/// open under FERRYX_HUB=on, while a generation runs (a start won the race), and on a machine
/// that may follow another holder (see [`follows_holder`]).
pub async fn park() {
    if std::env::var("FERRYX_HUB").ok().as_deref() == Some("on") {
        return;
    }
    let _transition = HUB_TRANSITION.lock().await;
    let (Some((hub, running)), Some(inputs)) = (supervisor_view(), slot_get(&HUB_INPUTS)) else {
        return;
    };
    if HUB_TASKS.is_retired()
        || running.lock().await.is_some()
        || follows_holder(&boot_lease_facts().await)
    {
        return;
    }
    BOOT_TASKS.abort_all();
    LEASE_CLIENT.abort_all();
    end_cron().await;
    forget_cron_pool();
    slot_set(&LEASE_HANDLE, None);
    install_lease_stop(None);
    set_lease_gate(None);
    install_holder_gate(None);
    crate::agent_control::fence::install_source(None);
    inputs.server.set_supervisor_lease(None);
    panel_autonomy::uninstall();
    slot_set(&SUPERVISOR_VIEW, None);
    slot_set(&SUPERVISOR_LAUNCH, None);
    bot_runtime_registry().clear();
    HUB_PUBLISHED.send_replace(false);
    ferryx_hub::storage::close_fully(&hub.pool).await;
    ferryx_hub::storage::disown();
    tracing::info!("ferryx hub is parked until hub start");
}

/// Whether a machine with a stopped hub may still follow another machine's supervisor lease:
/// it hosts a bot, is enrolled, and is not known to be its account's only lease machine. Its stopped hub stays open
/// so the lease client keeps naming the holder that pane observations are forwarded to.
pub fn follows_holder(facts: &BootLeaseFacts) -> bool {
    facts.hosted.bot().is_some()
        && facts.enrolled
        && facts
            .persisted
            .as_ref()
            .is_none_or(|lease| lease.account_machine_count != Some(1))
}

/// Loads the hub config for `bot`: `default` keeps [`HubConfig::load`] (honoring daemon env
/// and `~/.ferryx/hub/env`); every other bot reads only `<home>/.ferryx/hubs/<id>/{config.json,env}` (D5).
pub fn load_hub_config_for(
    bot: &ferryx_hub::supervisor_home::SupervisorId,
) -> Result<HubConfig, String> {
    if bot.is_default() {
        return HubConfig::load().map_err(|error| error.to_string());
    }
    let home = ferryx_hub::hub_env::home_dir()
        .ok_or_else(|| "cannot resolve home directory for supervisor bot config".to_owned())?;
    let bot_home = ferryx_hub::supervisor_home::supervisor_home_in(&home, bot);
    HubConfig::load_for(&bot_home, bot).map_err(|error| error.to_string())
}

/// The hub database `config` names (else the hosted bot's default).
pub fn hub_database(config: &HubConfig) -> std::path::PathBuf {
    config
        .database_path
        .clone()
        .unwrap_or_else(|| ferryx_hub::hub::database_path_for(&hosted_bot_or_default()))
}

/// The database of the hub `start` parked.
pub fn parked_database() -> std::path::PathBuf {
    hub_database(
        &slot_get(&HUB_INPUTS)
            .map(|inputs| inputs.config)
            .unwrap_or_default(),
    )
}

/// The existing hub database on a short-lived connection without migrations, `None` when there
/// is none or it cannot be opened. The caller closes it with [`ferryx_hub::storage::close_fully`].
pub async fn existing_pool(database: &std::path::Path) -> Option<ferryx_hub::goals::SqlitePool> {
    match ferryx_hub::storage::connect_existing(database).await {
        Ok(pool) => Some(pool),
        Err(error) => {
            tracing::debug!(%error, path = %database.display(), "hub database was not opened");
            None
        }
    }
}

/// The persisted `hub_stopped` flag of `bot`, read without opening the hub. A missing or
/// unreadable database counts as stopped for `default`, as [`ferryx_hub::control::is_stopped`]
/// fails closed; for any other bot only the owner's stop counts (see [`settle_stop`]).
pub async fn stored_stop(
    database: &std::path::Path,
    bot: &ferryx_hub::supervisor_home::SupervisorId,
) -> bool {
    let Some(pool) = existing_pool(database).await else {
        return bot.is_default();
    };
    let stopped = if bot.is_default() {
        ferryx_hub::control::is_stopped(&pool).await
    } else {
        ferryx_hub::control::stopped_by_owner(&pool).await
    }
    .unwrap_or(true);
    ferryx_hub::storage::close_fully(&pool).await;
    stopped
}

/// Whether `bot`'s opened hub stays stopped. A hub of `default` that was never started stays
/// stopped until `hub start` (it must not open Slack next to omo-gateway). Every other bot is
/// here because the owner hosted it, which starts its hub (D14), so a database without the flag is
/// recorded as started. A `hub stop` the owner made stands for every bot.
pub async fn settle_stop(
    pool: &ferryx_hub::goals::SqlitePool,
    bot: &ferryx_hub::supervisor_home::SupervisorId,
) -> bool {
    if !bot.is_default()
        && !ferryx_hub::control::stopped_by_owner(pool)
            .await
            .unwrap_or(true)
    {
        if let Err(error) = ferryx_hub::control::clear_stopped(pool).await {
            tracing::warn!(%error, %bot, "the hosted bot's hub was not recorded as started");
        }
    }
    ferryx_hub::control::is_stopped(pool).await.unwrap_or(true)
}

/// Puts back `hub_stopped=0` after stopping a predecessor's hub persisted a stop.
#[cfg(unix)]
pub async fn restore_running(database: &std::path::Path) {
    let Some(pool) = existing_pool(database).await else {
        return;
    };
    if let Err(error) = ferryx_hub::control::clear_stopped(&pool).await {
        tracing::warn!(%error, "hub_stopped was not restored after stopping the previous hub");
    }
    ferryx_hub::storage::close_fully(&pool).await;
}

/// Why the hub was not started.
#[derive(Debug, thiserror::Error)]
pub enum HubStartError {
    #[error("the supervisor hub is not open in this daemon")]
    Unavailable,
    #[error("this daemon handed the hub over to its successor")]
    HandedOver,
    #[error("hub start was not persisted: {0}")]
    Storage(String),
    /// Another machine holds the supervisor lease; this daemon stays on standby.
    #[error("another machine runs the supervisor")]
    Standby {
        holder_machine_id: Option<String>,
        holder_label: Option<String>,
    },
}

/// Clears the persisted stop and runs a generation unless one already runs. Returns whether
/// this call started it. `hub start` on the control socket and a paired phone both land here.
pub async fn start_generation(
    running: &tokio::sync::Mutex<Option<Generation>>,
    launch: &HubLaunch,
) -> Result<bool, HubStartError> {
    let lease = lease_gate();
    // The admission gate reads this daemon's sampler instead of its own `/proc` probes.
    ferryx_hub::lanes::guard::install_resource_source(Box::new(hub_resource_sample));
    gated_start(running, &launch.hub.pool, lease.as_deref(), || {
        open_held_generation(launch.clone())
    })
    .await
}

/// Clears the persisted stop and runs `spawn` into the empty slot, but only on the lease holder:
/// a standby first asks for the lease (never forced) and is refused with the holder when the
/// relay says no, before anything is written. The slot is taken before the lease is asked for, so
/// the lease follower, which hears of the same grant, starts nothing beside this start.
pub async fn gated_start<F, Fut, G>(
    running: &tokio::sync::Mutex<Option<Generation>>,
    pool: &ferryx_hub::goals::SqlitePool,
    lease: Option<&dyn LeaseGate>,
    spawn: F,
) -> Result<bool, HubStartError>
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = G>,
    G: Into<Option<Generation>>,
{
    // Serialised with park and a bot switch. No holder of this lock calls this function, so this
    // cannot deadlock.
    let _transition = HUB_TRANSITION.lock().await;
    if HUB_TASKS.is_retired() {
        return Err(HubStartError::HandedOver);
    }
    if pool.is_closed() {
        // The caller's hub was switched away or parked while this start waited.
        return Err(HubStartError::Unavailable);
    }
    let mut slot = running.lock().await;
    if let Some(lease) = lease {
        if !lease.allows_hub() {
            let role = lease
                .try_acquire()
                .await
                .unwrap_or_else(|| lease.current_role());
            if !lease.allows_hub() {
                return Err(standby_error(&role));
            }
        }
    }
    if let Err(error) = ferryx_hub::control::clear_stopped(pool).await {
        tracing::warn!(%error, "hub start did not clear the stopped flag");
        return Err(HubStartError::Storage(error.to_string()));
    }
    crate::supervisor_checkpoint::shared().set_hub_stopped(false);
    // The cron scheduler idles while the owner's stop stands; wake it.
    ferryx_hub::schedule::poke_scheduler();
    if slot.is_some() {
        return Ok(false);
    }
    *slot = spawn().await.into();
    if slot.is_none() {
        return Err(HubStartError::Unavailable);
    }
    Ok(true)
}

/// The side effects of opening a generation, behind a seam tests count.
#[async_trait]
pub trait GenerationEffects: Send + Sync {
    /// Refreshes the owner-directive projection before anything is delivered.
    async fn refresh_directives(&self, _launch: &HubLaunch) {}
    /// Posts the stored chat replies (Slack, Discord).
    async fn flush_pending(&self, pool: &ferryx_hub::goals::SqlitePool);
    /// Launches the supervisor pane.
    async fn launch_pane(&self, launch: &HubLaunch, cwd: &str, command: &[String]);
    /// Starts the generation's tasks.
    async fn spawn(&self, launch: &HubLaunch) -> Generation;
    /// Runs the hub's start self-check and posts its line when the outcome changed.
    async fn self_check(&self, _launch: &HubLaunch) {}
    /// Starts (or restarts on the launch's pool) the cron scheduler and sockets, which run on
    /// every lease role.
    async fn start_cron(&self, _launch: &HubLaunch) {}
}

/// The daemon's real effects.
pub struct DaemonEffects;

#[async_trait]
impl GenerationEffects for DaemonEffects {
    async fn refresh_directives(&self, launch: &HubLaunch) {
        // The owner-directive projection is refreshed when this machine opens a holder
        // generation, never on a standby's daemon start. It runs before the boot flush so stored
        // replies are checked against the directives.
        if let Err(error) = ferryx_hub::owner_directives::current(&launch.hub.pool).await {
            tracing::warn!(%error, "owner directives were not initialized");
        }
    }

    async fn flush_pending(&self, pool: &ferryx_hub::goals::SqlitePool) {
        if let Err(error) = ferryx_hub::chat::reply::flush_pending(pool).await {
            tracing::warn!(%error, "stored chat replies were not flushed");
        }
    }

    async fn launch_pane(&self, launch: &HubLaunch, cwd: &str, command: &[String]) {
        if let Err(error) = launch.bridge.launch_pane(cwd, command).await {
            tracing::warn!(%error, "supervisor pane was not launched");
        }
    }

    async fn spawn(&self, launch: &HubLaunch) -> Generation {
        // Every pane guard this generation arms or renews (role panes, kept workers, the first
        // drain) asks the control socket, so it listens before anything starts (E2E-9).
        if !control_ready(CONTROL_BIND_BOUND).await {
            tracing::warn!(gap = ?ferryx_hub::supervisor::command_guard::gap(), "the hub control socket is not listening; panes started now are refused their guard");
        }
        spawn_generation(launch, ferryx_hub::supervisor::SupervisorRuntime::new()).await
    }

    async fn self_check(&self, launch: &HubLaunch) {
        use ferryx_hub::readiness::{post_queued_line, queue_self_check};
        // Concurrent runs hand their lines over in the order they recorded them.
        static ORDER: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
        let order = ORDER.lock().await;
        // Skipped while the lease view settles.
        let Some(settings) = delivery_settings(launch).await else {
            return;
        };
        let facts = boot_facts(launch).await;
        let pool = &launch.hub.pool;
        let check = queue_self_check(pool, &settings.home, &facts);
        let lines = match settings.run(check).await {
            Ok(lines) => lines,
            Err(error) => {
                tracing::warn!(%error, "hub start self-check did not run");
                return;
            }
        };
        note_self_check_lines(&facts, &lines);
        drop(order);
        // A standby's lines go out through `retry_unsent_lines` alone, which may wait for the
        // relay; the hub start and the lease client that wait for this check may not.
        if runs_hub(&facts) {
            let delivery = SelfCheckDelivery::new(settings);
            let settings = &delivery.settings;
            settings
                .run(post_queued_line(pool, &settings.home, &lines))
                .await;
        }
    }

    async fn start_cron(&self, launch: &HubLaunch) {
        install_pinning().await;
        // Job panes are guarded through the control socket too.
        if !control_ready(CONTROL_BIND_BOUND).await {
            tracing::warn!(gap = ?ferryx_hub::supervisor::command_guard::gap(), "the hub control socket is not listening; job panes started now are refused their guard");
        }
        start_cron(launch.hub.pool.clone(), &launch.bridge);
    }
}

/// The directory the supervisor pane launches in, `None` when no pane is armed: the configured
/// supervisor cwd, else the daemon's own working directory.
fn supervisor_pane_cwd(config: &HubConfig) -> Option<std::path::PathBuf> {
    if !config.supervisor_pane {
        return None;
    }
    let cwd = config
        .supervisor_cwd
        .clone()
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_default());
    Some(cwd)
}

/// What the start self-check knows that the hub database does not. The workspace is resolved
/// only for an armed supervisor pane, the one launch that goes into a directory of the daemon's
/// choosing: lanes launch in their own repositories and Slack turns need no pane. Without a
/// pane, resolving the daemon's working directory (`/` under launchd) would report a workspace
/// nothing launches in.
pub async fn boot_facts(launch: &HubLaunch) -> ferryx_hub::readiness::BootFacts {
    let workspace = match supervisor_pane_cwd(&launch.config) {
        Some(cwd) => launch
            .bridge
            .lane_workspace(&cwd.to_string_lossy())
            .await
            .map(drop)
            .map_err(|error| error.to_string()),
        None => Ok(()),
    };
    ferryx_hub::readiness::BootFacts {
        owner_missing: launch.hub.missing_owner_variable(),
        workspace,
        lease: lease_gate().map(|gate| lease_status(Some(gate.as_ref()))),
        no_holder_span: lease_gate().and_then(|gate| gate.no_holder_span()),
    }
}

/// The side effects of a running hub that must never run on a standby: owner directives are
/// refreshed, stored chat replies are posted and the supervisor pane is launched, then the
/// generation's tasks start. The caller took the lease's state over first ([`take_over_state`]).
async fn open_generation(launch: &HubLaunch) -> Generation {
    if let Some(bot) = hosted_bot() {
        crate::supervisor_final_release::withdraw(&bot).await;
    }
    crate::supervisor_checkpoint::shared().note_running();
    launch.effects.refresh_directives(launch).await;
    launch.effects.flush_pending(&launch.hub.pool).await;
    if let Some(cwd) = supervisor_pane_cwd(&launch.config) {
        let preset = ferryx_hub::meta::pane::SupervisorPanePreset::from_parts(cwd, Vec::new());
        tracing::info!(title = %preset.title, "supervisor pane preset is armed");
        if !preset.command.is_empty() {
            launch
                .effects
                .launch_pane(launch, &preset.cwd.to_string_lossy(), &preset.command)
                .await;
        }
    }
    launch.effects.spawn(launch).await
}

/// The generation a booting hub runs: none while the owner stopped it, none on a standby.
pub async fn boot_generation(
    launch: &HubLaunch,
    stopped: bool,
    lease: Option<&dyn LeaseGate>,
) -> Option<Generation> {
    let standby = lease.is_some_and(|lease| !lease.allows_hub());
    if stopped || standby {
        return None;
    }
    open_held_generation(launch.clone()).await
}

/// The boot of [`start_opened`]: the running slot is published with the hub for the view, the
/// phone and control.sock, and the boot generation (if any) goes into it. The relay may have
/// granted the lease already: a grant that names a state to import is left to [`follow_lease`], as
/// the opener holds [`HUB_TRANSITION`]. An import there would hold up every later switch and park,
/// which can abort the follower at once.
pub async fn boot_hub(
    launch: &HubLaunch,
    stopped: bool,
    lease: Option<&dyn LeaseGate>,
) -> Arc<tokio::sync::Mutex<Option<Generation>>> {
    let running = Arc::new(tokio::sync::Mutex::new(None));
    // Taken before the slot is published, so nobody sees the hub as not running meanwhile.
    let mut slot = running.lock().await;
    publish_hub(launch, &running);
    let active_bot = hosted_bot_or_default();
    let bot_scope = ferryx_hub::running_bot::BotScope::current();
    bot_runtime_registry().register(
        active_bot,
        BotRuntimeEntry {
            scope: bot_scope,
            http_router: None,
        },
    );
    // The lease client sends the start with every grant, so the follower hears of this one.
    let imports = lease.is_some()
        && crate::supervisor_checkpoint::shared()
            .pending_import()
            .is_some();
    if !imports {
        *slot = boot_generation(launch, stopped, lease).await;
    }
    drop(slot);
    running
}

/// Lease loss: aborts the running generation and waits for its tasks. Unlike `hub stop` it
/// never writes hub_stopped, which stays the owner's choice. Returns whether one ran.
pub async fn stand_down(running: &tokio::sync::Mutex<Option<Generation>>) -> bool {
    let Some(generation) = running.lock().await.take() else {
        return false;
    };
    generation.end().await;
    true
}

/// [`stand_down`] with the supervisor's panes stopped, then the final checkpoint and only then the
/// lease release. A pane that would not stop keeps the lease, as an unpublished checkpoint does.
pub async fn stand_down_then_release<P, PF, R, RF>(
    running: &tokio::sync::Mutex<Option<Generation>>,
    publish: P,
    release: R,
) -> crate::supervisor_checkpoint::CleanStop
where
    P: FnOnce() -> PF,
    PF: std::future::Future<Output = Result<Option<String>, String>>,
    R: FnOnce() -> RF,
    RF: std::future::Future<Output = bool>,
{
    // Another computer may take the supervisor after the release: its panes stop here first.
    let handed = super::supervisor_move::stand_down_handing_on(running).await;
    if !handed.unstopped.is_empty() {
        super::supervisor_move::resume_role_spawns();
        return crate::supervisor_checkpoint::CleanStop::NotPublished {
            error: super::supervisor_move::panes_running(&handed.unstopped).message,
        };
    }
    let stopped = crate::supervisor_checkpoint::publish_then_release(publish, release).await;
    if !matches!(
        stopped,
        crate::supervisor_checkpoint::CleanStop::Released { .. }
    ) {
        super::supervisor_move::resume_role_spawns();
    }
    stopped
}

/// Which lease fence the hosted bot's hub last acted on (`None` before any promotion or after a
/// stand-down): it imported what that lease records and started, or stays stopped.
#[cfg(not(any(test, feature = "test-support")))]
static LEASE_FOLLOWED: std::sync::LazyLock<Arc<tokio::sync::watch::Sender<Option<u64>>>> =
    std::sync::LazyLock::new(|| Arc::new(tokio::sync::watch::channel(None).0));
#[cfg(any(test, feature = "test-support"))]
thread_local! {
    static LEASE_FOLLOWED: Arc<tokio::sync::watch::Sender<Option<u64>>> =
        Arc::new(tokio::sync::watch::channel(None).0);
}

pub fn lease_followed() -> Arc<tokio::sync::watch::Sender<Option<u64>>> {
    #[cfg(not(any(test, feature = "test-support")))]
    return Arc::clone(&LEASE_FOLLOWED);
    #[cfg(any(test, feature = "test-support"))]
    return LEASE_FOLLOWED.with(Arc::clone);
}

/// Follows the lease client's start/stop decisions: `false` stands the generation down,
/// `true` (promotion) runs `promote` into the empty slot. A grant that names a state to import
/// ends a generation that started before it: that one runs on this machine's older state.
pub async fn follow_lease<F, Fut>(
    mut wanted: tokio::sync::watch::Receiver<bool>,
    running: Arc<tokio::sync::Mutex<Option<Generation>>>,
    mut promote: F,
) where
    F: FnMut() -> Fut + Send + 'static,
    Fut: std::future::Future<Output = Option<Generation>> + Send,
{
    while wanted.changed().await.is_ok() {
        let run = *wanted.borrow_and_update();
        if run {
            let fence = super::lease_handle().map_or(0, |handle| handle.current_fence());
            // Only the holder's round frees the tokens the bot no longer uses.
            ferryx_hub::chat_gate::gate().wake();
            super::supervisor_move::resume_role_spawns();
            let mut slot = running.lock().await;
            if crate::supervisor_checkpoint::shared()
                .pending_import()
                .is_some()
            {
                if let Some(older) = slot.take() {
                    older.end().await;
                }
            }
            if slot.is_none() {
                *slot = promote().await;
                if slot.is_some() {
                    tracing::info!("supervisor lease held; hub generation started");
                }
            }
            lease_followed().send_replace(Some(fence));
        } else {
            lease_followed().send_replace(None);
            // The holder predicate already refuses this computer's tools and posts; now its
            // supervisor panes stop, and nothing it did past its last checkpoint counts as final.
            let handed = super::supervisor_move::stand_down_handing_on(&running).await;
            if handed.ran {
                crate::supervisor_checkpoint::shared().forget_published();
                tracing::info!(
                    "supervisor lease lost; hub generation stopped, hub_stopped unchanged"
                );
            }
            super::supervisor_move::fence_until_stopped(handed.unstopped);
        }
    }
}

/// `hub.sqlite.incoming` next to `database`: what a checkpoint import staged.
pub fn staged_database(database: &std::path::Path) -> Option<std::path::PathBuf> {
    database
        .parent()
        .map(|dir| dir.join(ferryx_hub::checkpoint_import::INCOMING_DB))
}

/// Seals a database a checkpoint import staged next to `database` and closes `pool`, so the
/// next hub open merges this machine's rows into it and swaps it in through the import's own swap
/// (under the open lock; the old file and its `-wal`/`-shm` are kept as
/// `hub.sqlite.pre-move-<ts>`, and one that fails leaves the old database).
/// Returns whether one was staged. Only called while no generation runs, so nothing else
/// writes the closed pool.
pub async fn close_for_staged_swap(
    pool: &ferryx_hub::goals::SqlitePool,
    database: &std::path::Path,
) -> Result<bool, HubError> {
    let Some(incoming) = staged_database(database) else {
        return Ok(false);
    };
    if !tokio::fs::try_exists(&incoming).await.unwrap_or(false) {
        return Ok(false);
    }
    ferryx_hub::storage::seal(&incoming)
        .await
        .map_err(|error| HubError::message(format!("staged hub database not sealed: {error}")))?;
    // Nothing may keep using the stores of the pool about to close.
    panel_autonomy::uninstall();
    // Resolves once every connection of the old pool is closed, so the swap can rename the file.
    ferryx_hub::storage::close_fully(pool).await;
    Ok(true)
}

/// The hub as the lease this machine holds wants it: imports the checkpoint a grant left to
/// import, reopens the hub on the staged database, and only then records the takeover as finished,
/// which lets this machine publish. `None`, with the reason kept for status and `host`, when any of
/// that failed: the hub does not run and the import stays owed, for the next start, the next grant
/// or a daemon restart.
async fn take_over_state(launch: HubLaunch) -> Option<HubLaunch> {
    let state = crate::supervisor_checkpoint::shared();
    let owed = state.takeover();
    let taken = match swap_staged_state(launch).await {
        Ok(launch) => state
            .finish_takeover(owed)
            .await
            .map(|()| launch)
            .map_err(HubError::message),
        Err(error) => {
            // Whatever was staged or swapped in is not trusted: the next attempt imports again. The
            // live database has this machine's rows still, whichever of the two it is.
            state.forget_own();
            Err(error)
        }
    };
    let failed = taken.as_ref().err().map(ToString::to_string);
    if let Some(error) = &failed {
        tracing::warn!(%error, "the hub did not open on the state it took over");
    }
    state.note_start_failed(failed);
    taken.ok()
}

#[cfg(any(test, feature = "test-support"))]
thread_local! {
    /// Where the next takeover on this test thread stops, until the test lets it go on.
    pub static TAKEOVER_STOP: std::cell::RefCell<Option<Arc<TakeoverStop>>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(any(test, feature = "test-support"))]
pub struct TakeoverStop {
    pub at: &'static str,
    pub reached: tokio::sync::Notify,
    pub go_on: tokio::sync::Notify,
}

#[cfg(any(test, feature = "test-support"))]
pub async fn takeover_reaches(point: &str) {
    // One takeover only: a later one, such as another bot's, has nobody to let it go on.
    let stop = TAKEOVER_STOP.with(|stop| stop.borrow_mut().take_if(|stop| stop.at == point));
    if let Some(stop) = stop {
        stop.reached.notify_one();
        stop.go_on.notified().await;
    }
}

async fn swap_staged_state(mut launch: HubLaunch) -> Result<HubLaunch, HubError> {
    let database = launch
        .config
        .database_path
        .clone()
        .unwrap_or_else(|| ferryx_hub::hub::database_path_for(&hosted_bot_or_default()));
    let state = crate::supervisor_checkpoint::shared();
    let owes = state.pending_import().is_some();
    // An attempt that failed after the swap left the hub closed: this one opens it again.
    let closed = launch.hub.pool.is_closed();
    // An attempt that failed late may have swapped the other machine's stop in already. Without
    // one, unreadable counts as stopped, as everywhere.
    let stopped_here = if owes || closed {
        state.hub_stopped()
    } else {
        ferryx_hub::control::is_stopped(&launch.hub.pool)
            .await
            .unwrap_or(true)
    };
    // A takeover granted against a pulled checkpoint stages it first (todo 7's import).
    if let Some(dir) = database.parent() {
        // A hub that never ran the bot has no supervisor identity. Unreadable counts as a copy.
        let own_copy = ferryx_hub::supervisor::identities(&launch.hub.pool)
            .await
            .map_or(true, |identities| !identities.is_empty());
        crate::supervisor_move::import_pending(dir, own_copy)
            .await
            .map_err(|error| HubError::message(format!("{}: {}", error.code, error.message)))?;
    }
    #[cfg(any(test, feature = "test-support"))]
    if owes {
        takeover_reaches("staged").await;
    }
    let staged = match close_for_staged_swap(&launch.hub.pool, &database).await {
        Ok(staged) => staged,
        Err(error) => {
            // Left there, every later open of this hub would swap it in. The import is repeated.
            if let Some(incoming) = staged_database(&database).filter(|_| owes) {
                if let Err(error) = tokio::fs::remove_file(&incoming).await {
                    tracing::warn!(%error, "an unusable staged hub database was not removed");
                }
            }
            return Err(error);
        }
    };
    if !staged && !closed {
        return Ok(launch);
    }
    if staged {
        // Outbox ids of the database this one replaces: they name other rows from here on.
        let _ = UNSENT_LINES.send_replace(UnsentLines::default());
    }
    // Hub::open applies the staged swap before its pool exists.
    let hub = Hub::open(launch.config.clone(), launch.bridge.clone()).await?;
    #[cfg(any(test, feature = "test-support"))]
    takeover_reaches("swapped").await;
    if let Err(error) = ferryx_hub::lanes::kibitzer::ensure_schema(&hub.pool).await {
        tracing::warn!(%error, "kibitzer schema was not created");
    }
    launch.hub = hub;
    // The database carries its last holder's stop, which was about that machine: this one was
    // given the lease because its own owner did not stop the hub here (D14).
    if !stopped_here {
        if let Err(error) = ferryx_hub::control::clear_stopped(&launch.hub.pool).await {
            tracing::warn!(%error, "the previous machine's hub stop was not cleared");
        }
    }
    if let Some((_, running)) = supervisor_view() {
        publish_hub(&launch, &running);
    }
    panel_autonomy::install(&launch).await;
    launch.effects.start_cron(&launch).await;
    tracing::info!(path = %database.display(), "hub reopened on the staged database");
    Ok(launch)
}

/// The one way a generation starts, at boot, at a promotion and at `hub start`: on the state the
/// lease names. Callers hold the running slot, so [`follow_lease`] acts afterwards on a grant that
/// arrives meanwhile.
async fn open_held_generation(launch: HubLaunch) -> Option<Generation> {
    let launch = take_over_state(launch).await?;
    Some(open_generation(&launch).await)
}

/// Promotion (Standby -> Holder): takes the lease's state over, then runs a generation when the
/// owner has not stopped the hub (or FERRYX_HUB=on).
pub async fn promote_generation() -> Option<Generation> {
    let launch = take_over_state(supervisor_launch()?).await?;
    let forced_on = std::env::var("FERRYX_HUB").ok().as_deref() == Some("on");
    if !forced_on && settle_stop(&launch.hub.pool, &hosted_bot_or_default()).await {
        tracing::info!("supervisor lease held; hub stays stopped until hub start");
        return None;
    }
    Some(open_generation(&launch).await)
}

/// A person starts the stopped hub from another surface. `by` names who, as for a lane pause.
/// Like `ferryx hub start`, it never restarts the daemon, so live PTY sessions stay up.
pub async fn start_supervisor(state: &RemoteGatewayState, by: &str) -> Result<bool, HubStartError> {
    ensure_open().await;
    let (Some((_, running)), Some(launch)) = (supervisor_view(), supervisor_launch()) else {
        return Err(HubStartError::Unavailable);
    };
    let started = start_generation(&running, &launch).await?;
    if started {
        mark_committed();
    }
    tracing::info!(by, started, "supervisor hub start requested");
    crate::remote::server::agent_control_service::publish_supervisor_changed(
        state,
        json!({ "hub": "started" }),
    );
    Ok(started)
}

/// Handover commit: this daemon keeps serving retained sessions but no longer owns the hub.
/// Slack, the cron scheduler and sockets, `:9119`, the watchers and the control listener end
/// here, before the successor's hub starts, so there is never a second Socket Mode connection
/// or a second scheduler. `hub_stopped` is left as it is: the successor reads it to decide
/// whether to open the hub. Cron jobs claimed but not started are given back to the successor
/// before the commit is answered ([`hand_over_cron`]).
pub fn retire_for_handover() {
    // A command waiting for the owner ends refused at once: on Windows its wait would keep the
    // control pipe whose name the successor takes.
    ferryx_hub::supervisor::command_guard::end_owner_waits();
    // The hub's own tasks first: from then on no scheduler pass claims anything.
    let hub = HUB_TASKS.retire();
    // The lease client is aborted with the other hub tasks, without a release: the handover
    // (plan todo 9) freezes the lease and hands it to the successor on commit.
    let boot =
        BOOT_TASKS.retire().unwrap_or(0) + LEASE_CLIENT.retire().unwrap_or(0) + retire_cron();
    // The successor's hub may own the database from here.
    ferryx_hub::storage::disown();
    if let Some(aborted) = hub.map(|aborted| aborted + boot) {
        tracing::info!(aborted, "hub stopped at handover commit; the successor owns Slack, cron, :9119 and control.sock");
    }
}

/// Switches the bot this daemon hosts (`host <id>` with `Some(id)`, `unhost` with `None`, D14).
/// Stops only the hub generation and its boot/cron tasks, updates `~/.ferryx/supervisors.json`,
/// updates the active bot state, and opens the new bot's home (or leaves the hub parked on
/// `unhost`). `control.sock` (`HUB_TASKS`) and every PTY session stay alive. Returns what
/// was hosted before, or `None` when `target` already was. Run it through [`super::bots`]: outside a request's admission, which stays
/// bound to the old bot, and in its own task, so a caller that hangs up does not stop it halfway.
pub async fn switch_hosted_bot(
    server: impl IntoHubDaemonHost,
    expected: Option<ferryx_hub::supervisor_home::SupervisorId>,
    target: Option<ferryx_hub::supervisor_home::SupervisorId>,
) -> Result<Option<LeftBot>, RequestFailure> {
    let home = super::bots::home()?;
    switch_hosted_bot_in(&home, server, expected, target, super::bots::open).await
}

/// Whether a handover gave this daemon's hub to its successor.
pub fn handed_over() -> bool {
    #[cfg(any(test, feature = "test-support"))]
    if TEST_HANDED_OVER.with(std::cell::Cell::get) {
        return true;
    }
    HUB_TASKS.is_retired()
}

#[cfg(any(test, feature = "test-support"))]
thread_local! {
    /// Stands in for a handover commit on this test thread: retiring [`HUB_TASKS`] is final for
    /// the whole process.
    pub static TEST_HANDED_OVER: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// [`switch_hosted_bot`] rooted at `home` and opening the new bot via `open`. A new bot whose hub
/// does not open is given up again: the settings, the hosted state and (when it was open) the hub
/// of the previous bot come back, and the switch is `SUPERVISOR_SWITCH_FAILED`.
///
/// A switch decided for the `expected` bot changes nothing once another one is hosted: it is
/// compared here, after every switch that was ahead of this one.
pub async fn switch_hosted_bot_in<O, F>(
    home: &std::path::Path,
    server: impl IntoHubDaemonHost,
    expected: Option<ferryx_hub::supervisor_home::SupervisorId>,
    target: Option<ferryx_hub::supervisor_home::SupervisorId>,
    open: O,
) -> Result<Option<LeftBot>, RequestFailure>
where
    O: Fn(Arc<dyn HubDaemonHost>, HubConfig) -> F,
    F: std::future::Future<Output = Result<(), String>>,
{
    let server = server.into_hub_daemon_host();
    let _transition = HUB_TRANSITION.lock().await;
    if handed_over() {
        return Err(RequestFailure::new(
            "INVALID_STATE",
            "this daemon handed the hub over to its successor",
        ));
    }
    if let Some(expected) = expected.filter(|bot| hosted_state().bot() != Some(bot)) {
        return Err(RequestFailure::new(
            super::SUPERVISOR_NOT_HOSTED,
            format!(
                "this machine no longer hosts supervisor bot '{expected}'; nothing was stopped"
            ),
        ));
    }
    // The new bot's config is loaded before anything changes: a bad one refuses the switch and
    // leaves the running bot and supervisors.json as they are.
    let (home_buf, saved_target) = (home.to_path_buf(), target.clone());
    let (config, before) = settings_step(move || {
        let config = saved_target
            .as_ref()
            .map(|bot| {
                let bot_home = ferryx_hub::supervisor_home::supervisor_home_in(&home_buf, bot);
                HubConfig::load_for(&bot_home, bot).map_err(|error| {
                    RequestFailure::new(super::bots::SUPERVISOR_CONFIG_INVALID, error.to_string())
                })
            })
            .transpose()?;
        let before =
            ferryx_hub::supervisor_home::load_supervisors_in(&home_buf).map_err(file_failure)?;
        // D9: on a hosting machine memorySyncGroup cannot differ from the hosted bot(s).
        let next_group = if saved_target.is_some() && before.memory_sync_group != saved_target {
            None
        } else {
            before.memory_sync_group.clone()
        };
        let settings = ferryx_hub::supervisor_home::MachineSupervisors::single(
            saved_target.clone(),
            next_group,
        );
        ferryx_hub::supervisor_home::save_supervisors_in(&home_buf, &settings)
            .map_err(file_failure)?;
        Ok((config, before))
    })
    .await?;

    let previous = hosted_state();
    let previous_inputs = slot_get(&HUB_INPUTS);
    let was_open = slot_get(&SUPERVISOR_VIEW).is_some();
    let wanted = target.map_or(HostedBot::Unhosted, HostedBot::Bot);
    if previous == wanted && previous_inputs.is_some() {
        return Ok(None);
    }
    let lost = close_hosted_hub(&server).await;
    // A handover can commit while the old bot ends. The successor reads supervisors.json, which
    // already names the new bot, and this daemon must not open a hub beside it.
    if handed_over() {
        set_hosted_state(wanted);
        return Err(handed_over_midway());
    }
    let entered = enter_hosted(&server, wanted.clone(), config, Some(&open)).await;
    if handed_over() {
        // The hub it may have opened ends here; its tasks ended with the registries.
        close_hosted_hub(&server).await;
        set_hosted_state(wanted);
        return Err(handed_over_midway());
    }
    let Err(error) = entered else {
        return Ok(Some(LeftBot {
            hosted: previous,
            lost,
        }));
    };

    tracing::warn!(%error, ?previous, "the new supervisor bot did not open; going back");
    let home_buf = home.to_path_buf();
    let restored = settings_step(move || {
        ferryx_hub::supervisor_home::save_supervisors_in(&home_buf, &before).map_err(file_failure)
    })
    .await;
    // The failed open may have started its publisher or lease client already.
    close_hosted_hub(&server).await;
    let reopen = Some(&open).filter(|_| was_open);
    let back = enter_hosted(
        &server,
        previous,
        previous_inputs.map(|inputs| inputs.config),
        reopen,
    )
    .await;
    let mut message = format!("the bot's hub did not open ({error}); the previous bot is back");
    if let Err(error) = back {
        message.push_str(&format!(", its hub opens on the next request ({error})"));
    }
    if let Err(failure) = restored {
        message.push_str(&format!(
            ", but supervisors.json still names the new bot ({})",
            failure.message
        ));
    }
    Err(RequestFailure::new(
        super::bots::SUPERVISOR_SWITCH_FAILED,
        message,
    ))
}

/// Names the bot group this machine syncs agent memory with while it hosts no bot (D9,
/// `None` syncs nothing). A hosting machine's group is its hosted bot and cannot differ.
pub async fn set_memory_sync_group(
    group: Option<ferryx_hub::supervisor_home::SupervisorId>,
) -> Result<(), RequestFailure> {
    let home = super::bots::home()?;
    let _transition = HUB_TRANSITION.lock().await;
    settings_step(move || {
        let mut settings =
            ferryx_hub::supervisor_home::load_supervisors_in(&home).map_err(file_failure)?;
        if !settings.is_unhosted() {
            if let Some(ref chosen) = group {
                if settings.hosts(chosen) {
                    if settings.memory_sync_group.as_ref() == Some(chosen) {
                        return Ok(());
                    }
                    settings.memory_sync_group = group;
                    return ferryx_hub::supervisor_home::save_supervisors_in(&home, &settings)
                        .map_err(file_failure);
                }
            }
            let hosted = settings
                .primary_hosted_bot()
                .expect("non-empty hosted_bots has primary");
            return Err(RequestFailure::new(
                super::bots::SUPERVISOR_GROUP_IS_HOSTED,
                format!("this machine hosts '{hosted}', so its memory syncs with '{hosted}'; run `ferryx-cli supervisor bots unhost` first"),
            ));
        }
        settings.memory_sync_group = group;
        ferryx_hub::supervisor_home::save_supervisors_in(&home, &settings).map_err(file_failure)
    })
    .await?;
    reload_memory_store().await;
    Ok(())
}

fn handed_over_midway() -> RequestFailure {
    RequestFailure::new(
        "OPERATION_OUTCOME_UNKNOWN",
        "this daemon handed the hub over to its successor during the switch; list the bots to see which one it hosts",
    )
}

fn file_failure(error: ferryx_hub::supervisor_home::SupervisorsFileError) -> RequestFailure {
    RequestFailure::new(error.code(), error.to_string())
}

/// One read-change-write of supervisors.json off the async runtime threads. Callers hold
/// [`HUB_TRANSITION`], so two changes never overwrite each other.
async fn settings_step<T: Send + 'static>(
    step: impl FnOnce() -> Result<T, RequestFailure> + Send + 'static,
) -> Result<T, RequestFailure> {
    ferryx_foundation::blocking::run_blocking(move || Ok(step()))
        .await
        .map_err(|error| RequestFailure::new("INTERNAL", error.message))?
}

/// How long a switch waits for the relay to answer the old bot's release.
const RELEASE_WAIT: std::time::Duration = std::time::Duration::from_secs(2);

/// The final checkpoint of a hub that ended at `fence`, with the release that records it kept until
/// the relay answers: the relay may be away, or the client may end before the answer.
pub async fn publish_final(
    launch: &HubLaunch,
    bot: &ferryx_hub::supervisor_home::SupervisorId,
    fence: u64,
    unkept: &parking_lot::Mutex<Option<String>>,
) -> Result<Option<String>, String> {
    let checkpoint = final_checkpoint(launch).await?;
    if let Some(checkpoint_id) = checkpoint.clone() {
        let release = crate::supervisor_final_release::FinalRelease {
            supervisor_id: bot.clone(),
            fence,
            checkpoint_id,
        };
        if let Err(error) = crate::supervisor_final_release::keep(release).await {
            tracing::warn!(%error, %bot, "the final supervisor release is sent once only: it was not stored");
            *unkept.lock() = Some(error);
        }
    }
    Ok(checkpoint)
}

/// A hub that never opened, or lost its lease client, may still owe the import of a state that was
/// handed to this machine. That state stays the bot's newest, so it is handed on.
async fn keep_owed_release(bot: &ferryx_hub::supervisor_home::SupervisorId) {
    let Some(path) = crate::supervisor_takeover::path_for(bot) else {
        return;
    };
    let Some(owed) = crate::supervisor_takeover::load(&path).await else {
        return;
    };
    let Some(checkpoint_id) = owed.newest() else {
        return;
    };
    let release = crate::supervisor_final_release::FinalRelease {
        supervisor_id: bot.clone(),
        fence: owed.fence,
        checkpoint_id,
    };
    if let Err(error) = crate::supervisor_final_release::keep(release).await {
        tracing::warn!(%error, %bot, "the state handed to this machine was not handed on");
    }
}

/// Why `bot` is given up without naming its state: the record of its last takeover cannot be
/// read, so no checkpoint of this hub was published and the next machine may run an older one.
async fn unreadable_takeover(
    bot: Option<ferryx_hub::supervisor_home::SupervisorId>,
) -> Option<String> {
    let record = match crate::supervisor_checkpoint::shared().takeover() {
        Some(record) => record,
        // The hub never opened, so the record was not loaded.
        None => {
            let path = crate::supervisor_takeover::path_for(&bot?)?;
            crate::supervisor_takeover::load(&path).await?
        }
    };
    (record.step == crate::supervisor_takeover::Step::Unreadable)
        .then_some(record.older_copy)
        .flatten()
        .map(|trouble| trouble.message)
}

/// The bot a switch stopped hosting here.
pub struct LeftBot {
    pub hosted: HostedBot,
    /// Why its final state may never reach the relay; `None` when it did, or is kept to be sent
    /// again, or there was none.
    pub lost: Option<String>,
}

/// Ends the hosted bot's generation and closes its hub; HUB_TASKS (control.sock) and every PTY
/// session remain untouched. No bot is served until [`enter_hosted`] sets the next one. Returns why
/// the bot's final state may never reach the relay ([`LeftBot::lost`]).
async fn close_hosted_hub(server: &Arc<dyn HubDaemonHost>) -> Option<String> {
    // The lease follower goes first so nothing restarts the generation. The lease client stays
    // until it sent the release: without it no release leaves this machine.
    BOOT_TASKS.abort_all();
    end_cron().await;
    let previous_lease = slot_get(&LEASE_HANDLE);
    slot_set(&LEASE_HANDLE, None);
    // An unreachable relay does not hold the switch up: the kept release is sent later.
    let release = || async {
        let handle = previous_lease.as_ref()?;
        tokio::time::timeout(RELEASE_WAIT, handle.release())
            .await
            .ok()
            .flatten()
    };
    // Also past the hold's deadline: unless another machine took the lease meanwhile, which the
    // relay then answers, this hub's database is still the bot's newest state.
    let held = previous_lease.as_ref().and_then(|handle| {
        let state = handle.state();
        Some((state.supervisor().clone(), state.held_fence()?))
    });
    let view = slot_get(&SUPERVISOR_VIEW);
    let unkept = parking_lot::Mutex::new(None);
    let lost = match (&view, slot_get(&SUPERVISOR_LAUNCH), held) {
        // As `hub stop`: the final checkpoint holds every write and precedes the release.
        (Some((_, running)), Some(launch), Some((bot, fence))) => {
            let stopped = stand_down_then_release(
                running,
                || publish_final(&launch, &bot, fence, &unkept),
                || async { release().await.is_some_and(|role| !role.runs_hub()) },
            )
            .await;
            match (stopped, unkept.into_inner()) {
                (crate::supervisor_checkpoint::CleanStop::NotPublished { error }, _) => {
                    Some(format!("its last state could not be written ({error})"))
                }
                (_, Some(error)) => Some(format!(
                    "the account relay was told of its last state once, and this machine could not keep that to tell it again ({error})"
                )),
                _ => None,
            }
        }
        (view, _, _) => {
            if let Some((_, running)) = view {
                if stand_down(running).await {
                    // It ran past its last checkpoint without the lease ([`follow_lease`]).
                    crate::supervisor_checkpoint::shared().forget_published();
                }
            }
            // Gives up a grant that is still on its way to this standby.
            release().await;
            if let Some(bot) = hosted_bot().filter(|_| !handed_over()) {
                keep_owed_release(&bot).await;
            }
            None
        }
    };
    let lost = match lost {
        Some(lost) => Some(lost),
        None => unreadable_takeover(hosted_bot()).await,
    };
    LEASE_CLIENT.abort_all();
    lease_followed().send_replace(None);
    crate::supervisor_checkpoint::shared().reset_for_bot();
    bot_runtime_registry().clear();
    // Neither bot is served until the new one is set below.
    set_hosted_state(HostedBot::Unreadable("SUPERVISOR_SWITCHING"));
    holder_link::LINK.note_holder(None);
    let _ = UNSENT_LINES.send_replace(UnsentLines::default());
    if let Some((hub, _)) = slot_get(&SUPERVISOR_VIEW) {
        forget_cron_pool();
        install_lease_stop(None);
        set_lease_gate(None);
        install_holder_gate(None);
        crate::agent_control::fence::install_source(None);
        server.set_supervisor_lease(None);
        panel_autonomy::uninstall();
        slot_set(&SUPERVISOR_VIEW, None);
        slot_set(&SUPERVISOR_LAUNCH, None);
        HUB_PUBLISHED.send_replace(false);
        ferryx_hub::storage::close_fully(&hub.pool).await;
        ferryx_hub::storage::disown();
    } else {
        forget_cron_pool();
        install_lease_stop(None);
        set_lease_gate(None);
        install_holder_gate(None);
        crate::agent_control::fence::install_source(None);
        server.set_supervisor_lease(None);
    }
    lost
}

/// Leaves this test thread as a killed daemon does: nothing is published or released, and only what
/// is on disk remains.
#[cfg(any(test, feature = "test-support"))]
pub async fn die_for_test() {
    BOOT_TASKS.abort_all();
    CRON_TASKS.abort_all();
    LEASE_CLIENT.abort_all();
    slot_set(&LEASE_HANDLE, None);
    if let Some((hub, running)) = slot_get(&SUPERVISOR_VIEW) {
        stand_down(&running).await;
        ferryx_hub::storage::close_fully(&hub.pool).await;
    }
    forget_cron_pool();
    install_lease_stop(None);
    set_lease_gate(None);
    install_holder_gate(None);
    crate::agent_control::fence::install_source(None);
    panel_autonomy::uninstall();
    slot_set(&SUPERVISOR_VIEW, None);
    slot_set(&SUPERVISOR_LAUNCH, None);
    HUB_PUBLISHED.send_replace(false);
    lease_followed().send_replace(None);
    crate::supervisor_checkpoint::shared().reset_for_bot();
}

/// Serves `hosted` after [`close_hosted_hub`]: its hub is opened through `open`, or stays parked
/// without one, and a machine hosting no bot parks with a gate that never runs a generation.
async fn enter_hosted<O, F>(
    server: &Arc<dyn HubDaemonHost>,
    hosted: HostedBot,
    config: Option<HubConfig>,
    open: Option<&O>,
) -> Result<(), String>
where
    O: Fn(Arc<dyn HubDaemonHost>, HubConfig) -> F,
    F: std::future::Future<Output = Result<(), String>>,
{
    set_hosted_state(hosted.clone());
    let inputs = |config: HubConfig| HubInputs {
        server: Arc::clone(server),
        config,
    };
    if hosted.bot().is_some() {
        seed_local_checkpoint(crate::remote::auth::canonical_remote_dir().as_deref()).await;
        reload_memory_store().await;
        // A bot whose config could not be read has none: its hub stays closed, not parked.
        slot_set(&HUB_INPUTS, config.clone().map(inputs));
        let (parked, opened) = match config.zip(open) {
            Some((config, open)) => {
                let opened = note_open(open(Arc::clone(server), config).await);
                (opened.is_err(), opened)
            }
            None => (true, Ok(())),
        };
        if parked {
            chat_tokens::start_parked(Arc::clone(server.remote_state())).await;
        }
        return opened;
    }
    crate::supervisor_checkpoint::shared().set_local(None);
    reload_memory_store().await;
    let (gate, _) = unleased_bot_gate(&hosted);
    set_lease_gate(Some(gate));
    slot_set(&HUB_INPUTS, Some(inputs(HubConfig::default())));
    slot_set(&OPEN_FAILED_AT, None);
    chat_tokens::start_parked(Arc::clone(server.remote_state())).await;
    tracing::info!(
        "this machine hosts no supervisor bot; hub parked without touching PTY sessions"
    );
    Ok(())
}

/// Moves the memory store to the bot just saved in supervisors.json. A failed reload has already
/// dropped the previous bot's store, so memory stays unavailable rather than serving it.
async fn reload_memory_store() {
    if let Err(failure) = super::memory_sync::reload_active_bot().await {
        tracing::warn!(code = %failure.code, "the supervisor memory store was not reloaded");
    }
}

pub async fn seed_local_checkpoint_for_boot() -> HostedBot {
    seed_local_checkpoint_for_boot_in(
        ferryx_hub::hub_env::home_dir(),
        crate::remote::auth::canonical_remote_dir(),
    )
    .await
}

pub async fn seed_local_checkpoint_for_boot_in(
    home: Option<std::path::PathBuf>,
    remote_dir: Option<std::path::PathBuf>,
) -> HostedBot {
    // Resolve the hosted bot(s) before reading the checkpoint store so a non-default bot is never
    // seeded with `default`'s checkpoint (and unhosted/unreadable settings clear any local seed).
    let read_home = home.clone();
    let (hosted, bots) =
        crate::ipc::run_blocking(move || Ok(read_hosted_bots_and_primary_in(read_home.as_deref())))
            .await
            .unwrap_or((
                HostedBot::Unreadable("SUPERVISORS_FILE_UNREADABLE"),
                Vec::new(),
            ));
    set_hosted_bots_state(hosted.clone(), bots);
    seed_local_checkpoint(remote_dir.as_deref()).await;
    hosted
}

/// Replaces the local checkpoint with the hosted bot's newest one, or none.
async fn seed_local_checkpoint(remote_dir: Option<&std::path::Path>) {
    let dir = crate::supervisor_checkpoint::checkpoint_dir_with(remote_dir);
    let newest = if let Some(dir) = dir {
        let store = crate::supervisor_checkpoint::CheckpointStore::new(dir);
        ferryx_foundation::task::spawn_blocking(move || store.newest())
            .await
            .ok()
            .flatten()
    } else {
        None
    };
    crate::supervisor_checkpoint::shared().set_local(newest);
}

/// Opens the hub after the daemon has announced ready. Failures are returned to the caller,
/// which logs them and leaves the daemon up. A hub the owner stopped is parked: only the
/// control listener runs, and nothing else (login PATH, database, checkpoint publisher, lease
/// client) starts until `hub start` or a supervisor surface opens it (see [`ensure_open`]).
pub async fn start(server: impl IntoHubDaemonHost) -> Result<(), String> {
    let server = server.into_hub_daemon_host();
    if std::env::var("FERRYX_HUB").ok().as_deref() == Some("off") {
        return Ok(());
    }
    // This daemon owns the hub from here; a later handover commit ends it again.
    server.on_handover_commit(retire_for_handover);
    // Held until the boot decision is made: a background reader of the lane order waits here
    // instead of taking a hub that is about to open for a parked one.
    let transition = HUB_TRANSITION.lock().await;
    let hosted = seed_local_checkpoint_for_boot().await;
    let Some(active_bot) = hosted.bot().cloned() else {
        // Unhosted or unreadable supervisors.json: never open `default`'s database or preempt
        // another daemon's control socket. Park with a non-running gate so callers receive
        // `SUPERVISOR_NOT_HOSTED` / file error instead of touching any hub database.
        own_hub(&server);
        let (gate, _) = unleased_bot_gate(&hosted);
        set_lease_gate(Some(gate));
        slot_set(
            &HUB_INPUTS,
            Some(HubInputs {
                server,
                config: HubConfig::default(),
            }),
        );
        serve_control();
        tracing::info!(
            ?hosted,
            "ferryx hub stayed parked: no hosted supervisor bot"
        );
        return Ok(());
    };
    let config = match load_hub_config_for(&active_bot) {
        Ok(config) => config,
        Err(error) => {
            // Its hub stays closed, but the owner can still host another bot (or this one again
            // once its config is repaired) or none.
            #[cfg(unix)]
            if !crate::daemon::logging::is_handover_successor()
                && ferryx_hub::lifecycle::control_socket_answers(
                    &ferryx_hub::control::control_socket(&home_dir()),
                )
                .await
            {
                return Err(error);
            }
            own_hub(&server);
            serve_control();
            return Err(error);
        }
    };
    let database = hub_database(&config);
    // Read before a predecessor's hub is stopped below: that stop persists hub_stopped=1.
    let persisted_stop = stored_stop(&database, &active_bot).await;
    // A database still to be converted is not given up on: the open below is refused while
    // another hub may run on it, and tried again until that hub is gone.
    let pending = pending_upgrade(&database).await;
    #[cfg(unix)]
    {
        let control = ferryx_hub::control::control_socket(&home_dir());
        if crate::daemon::logging::is_handover_successor() {
            // A predecessor from before 2026.1022.7 keeps its hub through the drain. Stop it over
            // control.sock; its stop persists hub_stopped=1, so the value read above is put back.
            // Only this daemon's own predecessor is stopped: a hub another daemon instance runs
            // on this HOME is left running, and this daemon opens none beside it.
            let predecessor = crate::daemon::logging::handover_predecessor();
            match ferryx_hub::lifecycle::control_socket_takeover(&control, predecessor).await {
                Err(held) => {
                    tracing::warn!(path = %control.display(), holder_pid = ?held.pid, ?predecessor, "{held}; this daemon opens no hub");
                    ferryx_hub::supervisor::command_guard::control_unservable(&held);
                    if !pending {
                        return Ok(());
                    }
                }
                Ok(()) => {
                    if ferryx_hub::lifecycle::preempt_foreign_hub(&control)
                        .await
                        .is_some()
                        && !persisted_stop
                    {
                        restore_running(&database).await;
                    }
                }
            }
        } else if !pending && ferryx_hub::lifecycle::control_socket_answers(&control).await {
            // Another daemon that shares this HOME (the user's own daemon, seen from a QA or dev
            // daemon) runs the hub. Only its handover successor may stop it: a stop releases the
            // supervisor lease, and two hubs on one database would both serve Slack and cron.
            tracing::warn!(path = %control.display(), "another daemon's hub answers control.sock; this daemon is not its handover successor, so it opens no hub and leaves that one running");
            return Ok(());
        }
    }
    own_hub(&server);
    // A checkpoint import staged a database that replaces this one: its stop flag is read once
    // the open swapped it in, so such a boot opens the hub.
    let staged = match staged_database(&database) {
        Some(incoming) => tokio::fs::try_exists(&incoming).await.unwrap_or(false),
        None => false,
    };
    // So was one swapped in by a takeover that did not get to clear that stop.
    let owed = match crate::supervisor_takeover::path_for(&active_bot) {
        Some(path) => crate::supervisor_takeover::load(&path)
            .await
            .is_some_and(|takeover| takeover.owes_running()),
        None => false,
    };
    let opened = boot_under(
        transition,
        HubInputs { server, config },
        persisted_stop && !staged && !owed,
        boot_lease_facts,
        open_hub,
    )
    .await;
    let checkpoints = crate::supervisor_checkpoint::shared();
    if pending || checkpoints.upgrade_refused().is_some() {
        HUB_TASKS.track(&ferryx_foundation::task::spawn(retry_refused_open(
            database,
            |retry_now| ensure_open_with(retry_now, open_hub),
        )));
    }
    opened
}

/// How often a hub start refused for a pending conversion is tried again.
const UPGRADE_RETRY: std::time::Duration = std::time::Duration::from_secs(5);

/// [`ferryx_hub::storage::upgrade_pending`], where a database that cannot be probed counts as
/// still to be converted.
async fn pending_upgrade(database: &std::path::Path) -> bool {
    ferryx_hub::storage::upgrade_pending(database)
        .await
        .unwrap_or_else(|error| {
            tracing::warn!(%error, path = %database.display(), "the hub database was not probed; it counts as still to be converted");
            true
        })
}

/// Opens the hub through `reopen` once the start that was refused or failed may go through. Ends
/// when the database is converted and neither stands. A hub the owner stopped is never opened, so
/// it stays parked. `reopen` is told to skip [`OPEN_RETRY_AFTER`] for a refusal.
async fn retry_refused_open<O, F>(database: std::path::PathBuf, mut reopen: O)
where
    O: FnMut(bool) -> F,
    F: std::future::Future<Output = ()>,
{
    loop {
        tokio::time::sleep(UPGRADE_RETRY).await;
        let refused = crate::supervisor_checkpoint::shared()
            .upgrade_refused()
            .is_some();
        if refused || slot_get(&OPEN_FAILED_AT).is_some() {
            reopen(refused).await;
        } else if !pending_upgrade(&database).await {
            return;
        }
    }
}

/// Refuses to open a hub whose database is still to be converted while another hub may be
/// running on it: only the daemon that may take the hub's control socket converts it (contract
/// section 8). A handover predecessor gets no exception: it is gone once its handover commit
/// stopped its hub tasks, and its listener with them.
async fn may_convert(database: &std::path::Path, control: &std::path::Path) -> Result<(), String> {
    if !pending_upgrade(database).await {
        return Ok(());
    }
    #[cfg(unix)]
    let free = *control_listening().borrow()
        || !ferryx_hub::lifecycle::control_socket_answers(control).await;
    // The first instance of the named pipe is this daemon's once it listens.
    #[cfg(windows)]
    let free = {
        let _ = control;
        control_ready(UPGRADE_RETRY).await
    };
    if free {
        Ok(())
    } else {
        Err(format!(
            "{}: another hub still serves the control socket; restart it to finish the update",
            ferryx_hub::storage::HUB_UPGRADE_PENDING
        ))
    }
}

/// Nothing else runs this machine's hub: a bot switch may replace it here, and the relay is told
/// which bot it hosts.
fn own_hub(server: &Arc<dyn HubDaemonHost>) {
    slot_set(&HUB_SERVER, Some(Arc::clone(server)));
    HUB_TASKS.track(&ferryx_foundation::task::spawn(
        super::bots::follow_hosting(Arc::clone(server.remote_state())),
    ));
}

/// The boot decision of [`start`]: park the hub (only the control listener) or open it through
/// `open`. Everything from publishing [`HUB_INPUTS`] to the end of the open runs under
/// [`HUB_TRANSITION`]: a supervisor surface that sees the hub parked meanwhile waits behind it
/// and then finds it open, so the hub is never opened twice (two publishers, two lease clients).
pub async fn boot<FF, FFut, O, OF>(
    inputs: HubInputs,
    stopped: bool,
    facts: FF,
    open: O,
) -> Result<(), String>
where
    FF: FnOnce() -> FFut,
    FFut: std::future::Future<Output = BootLeaseFacts>,
    O: FnOnce(Arc<dyn HubDaemonHost>, HubConfig) -> OF,
    OF: std::future::Future<Output = Result<(), String>>,
{
    let transition = HUB_TRANSITION.lock().await;
    boot_under(transition, inputs, stopped, facts, open).await
}

/// [`boot`] for a caller already holding [`HUB_TRANSITION`].
async fn boot_under<FF, FFut, O, OF>(
    _transition: tokio::sync::MutexGuard<'static, ()>,
    inputs: HubInputs,
    stopped: bool,
    facts: FF,
    open: O,
) -> Result<(), String>
where
    FF: FnOnce() -> FFut,
    FFut: std::future::Future<Output = BootLeaseFacts>,
    O: FnOnce(Arc<dyn HubDaemonHost>, HubConfig) -> OF,
    OF: std::future::Future<Output = Result<(), String>>,
{
    slot_set(&HUB_INPUTS, Some(inputs.clone()));
    let forced_on = std::env::var("FERRYX_HUB").ok().as_deref() == Some("on");
    if !forced_on && stopped && !follows_holder(&facts().await) {
        // Only machines whose owner has not stopped the hub take part in auto-promotion.
        crate::supervisor_checkpoint::shared().set_hub_stopped(true);
        serve_control();
        tracing::info!("ferryx hub is parked until hub start (or FERRYX_HUB=on)");
        return Ok(());
    }
    note_open(open(inputs.server, inputs.config).await)
}

/// Opens the hub: the hub children's login PATH, the database, the checkpoint publisher, the
/// lease client with its followers, and the boot generation unless the owner stopped the hub.
/// Called under [`HUB_TRANSITION`], at daemon start or when a parked hub is needed.
pub async fn open_hub(server: Arc<dyn HubDaemonHost>, config: HubConfig) -> Result<(), String> {
    let Some(bot) = hosted_state().bot().cloned() else {
        return Err("no hosted supervisor bot configured".to_owned());
    };
    // launchd gives the daemon a minimal PATH; resolve the login-shell PATH once so inbox
    // watchers, cron scripts, and every other hub child find imsg, zele, bun, and friends.
    if let Err(error) = ferryx_foundation::task::spawn_blocking(ferryx_hub::child_env::init).await {
        tracing::warn!(%error, "hub child PATH was not resolved at start");
    }
    #[cfg(any(feature = "hub-slack", feature = "hub-discord"))]
    let profiles = ferryx_hub::chat::router::ProfileRouter::new(config.profile_routes.clone());
    #[cfg(any(feature = "hub-slack", feature = "hub-discord"))]
    ferryx_hub::supervisor::channel_profile::install(profiles.clone());
    #[cfg(any(feature = "hub-slack", feature = "hub-discord"))]
    let meta_session_id = config
        .meta_session_id
        .clone()
        .unwrap_or_else(|| "meta".into());
    let bridge = Arc::new(
        DaemonBridge::new(DaemonClient::new(), Some(Arc::clone(server.remote_state())))
            .with_host(Arc::clone(&server)),
    );
    let checkpoints = crate::supervisor_checkpoint::shared();
    let control = ferryx_hub::control::control_socket(&home_dir());
    if let Err(refused) = may_convert(&hub_database(&config), &control).await {
        checkpoints.note_upgrade_refused(Some(refused.clone()));
        return Err(refused);
    }
    // Before the open: it pins the database's unpinned cron jobs to this machine and keeps this
    // machine's jobs across an imported database (`ferryx_hub::cron_pin`).
    install_pinning().await;
    let hub = match Hub::open(config.clone(), bridge.clone()).await {
        Ok(hub) => hub,
        Err(error) => {
            if error.code() == Some(ferryx_hub::storage::HUB_UPGRADE_PENDING) {
                checkpoints.note_upgrade_refused(Some(error.to_string()));
            }
            // `hub status` is asked here unless the owning hub serves the socket itself.
            #[cfg(unix)]
            if !ferryx_hub::lifecycle::control_socket_answers(&control).await {
                serve_control();
            }
            return Err(error.to_string());
        }
    };
    checkpoints.note_upgrade_refused(None);
    // Stored replies, the supervisor pane and the owner-directive refresh are side effects of
    // a running hub: they happen in `open_generation`, on the lease holder only.
    if let Err(error) = ferryx_hub::lanes::kibitzer::ensure_schema(&hub.pool).await {
        tracing::warn!(%error, "kibitzer schema was not created");
    }
    // A move reaches the holder over the paired encrypted channel; the publisher checkpoints
    // while this machine holds the lease and pulls the holder's checkpoint while it stands by.
    crate::supervisor_move::install_hosts(server.paired_hosts().clone());
    // Host ids an earlier import could not map (this machine's own relay URL among them) hold
    // their goals; map what this machine can map now.
    BOOT_TASKS.track(&ferryx_foundation::task::spawn(
        crate::supervisor_move::remap_unmapped_hosts(hub.pool.clone()),
    ));
    BOOT_TASKS.track(&spawn_checkpoint_publisher());
    let remote = Arc::clone(server.remote_state());
    let host = Arc::clone(&server);
    let facts = boot_lease_facts().await;
    let hosted = facts.hosted.clone();
    open_booted(
        HubLaunch {
            server,
            config,
            hub,
            bridge,
            #[cfg(any(feature = "hub-slack", feature = "hub-discord"))]
            profiles,
            #[cfg(any(feature = "hub-slack", feature = "hub-discord"))]
            meta_session_id,
            effects: Arc::new(DaemonEffects),
        },
        &bot,
        facts,
        move || remote.relay_client.read().clone(),
        move |relay: crate::remote::relay_client::RelayClient, wanted, carried| {
            let host = Arc::clone(&host);
            // The cron scheduler learns from the relay's sessions whether any relay arbitrates
            // the lease; one that never does leaves this machine the single job writer.
            follow_relay_lease(&relay);
            let hosted = hosted.clone();
            async move {
                // Only the bot this machine hosts is leased; hosting none binds a gate that
                // never runs a generation.
                match hosted.bot() {
                    Some(bot) => {
                        spawn_lease_client(relay, wanted, host, carried, bot.clone()).await
                    }
                    None => unleased_bot_gate(&hosted),
                }
            }
        },
        |_running, _launch| serve_control(),
    )
    .await;
    Ok(())
}

/// [`start_booted`] of the opened hub of `bot`: settles whether the hub is stopped and tracks the
/// followers.
pub async fn open_booted<C, R, B, Fut, S>(
    launch: HubLaunch,
    bot: &ferryx_hub::supervisor_home::SupervisorId,
    facts: BootLeaseFacts,
    relay: R,
    bind: B,
    serve: S,
) where
    C: Send + 'static,
    R: FnMut() -> Option<C> + Send + 'static,
    B: FnMut(
            C,
            tokio::sync::watch::Sender<bool>,
            Option<crate::daemon::supervisor_lease_client::LiveGrant>,
        ) -> Fut
        + Send
        + 'static,
    Fut: std::future::Future<Output = (Arc<dyn LeaseGate>, tokio::task::JoinHandle<()>)>
        + Send
        + 'static,
    S: FnOnce(Arc<tokio::sync::Mutex<Option<Generation>>>, HubLaunch) + Send,
{
    let forced_on = std::env::var("FERRYX_HUB").ok().as_deref() == Some("on");
    let state = crate::supervisor_checkpoint::shared();
    state
        .load_takeover(crate::supervisor_takeover::path_for(bot))
        .await;
    if state
        .takeover()
        .is_some_and(|takeover| takeover.owes_running())
    {
        // The open may have swapped the database of an unfinished takeover in, with its last
        // holder's stop.
        if let Err(error) = ferryx_hub::control::clear_stopped(&launch.hub.pool).await {
            tracing::warn!(%error, "the previous machine's hub stop was not cleared");
        }
    }
    let persisted_stop = settle_stop(&launch.hub.pool, bot).await;
    // Only machines whose owner has not stopped the hub take part in auto-promotion.
    crate::supervisor_checkpoint::shared().set_hub_stopped(persisted_stop);
    let followers = start_booted(
        launch,
        !forced_on && persisted_stop,
        facts,
        // Subscribed before the relay is read, so a relay published from here on binds the client.
        RELAY_PUBLISHED.subscribe(),
        relay,
        bind,
        serve,
    )
    .await;
    for task in &followers {
        BOOT_TASKS.track(task);
    }
}

/// [`start_opened`] with the pending lease `facts` call for: an enrolled (or
/// capability-latched) machine never opens a generation unleased while the relay client is
/// still being restored, nor when its gateway mode is not Relay.
pub async fn start_booted<C, R, B, Fut, S>(
    launch: HubLaunch,
    stopped: bool,
    facts: BootLeaseFacts,
    relay_published: tokio::sync::watch::Receiver<u64>,
    relay: R,
    bind: B,
    serve: S,
) -> [tokio::task::JoinHandle<()>; 2]
where
    C: Send + 'static,
    R: FnMut() -> Option<C> + Send + 'static,
    B: FnMut(
            C,
            tokio::sync::watch::Sender<bool>,
            Option<crate::daemon::supervisor_lease_client::LiveGrant>,
        ) -> Fut
        + Send
        + 'static,
    Fut: std::future::Future<Output = (Arc<dyn LeaseGate>, tokio::task::JoinHandle<()>)>
        + Send
        + 'static,
    S: FnOnce(Arc<tokio::sync::Mutex<Option<Generation>>>, HubLaunch) + Send,
{
    let pending = boot_pending_lease(facts, Arc::clone(launch.server.remote_state()));
    start_opened(
        launch,
        stopped,
        relay_published,
        relay,
        bind,
        pending,
        serve,
    )
    .await
}

/// The rest of [`start`] once the hub is open: the supervisor lease decides which of the
/// owner's machines runs the hub, so the lease client over `relay()` binds (through `bind`)
/// and is installed before the boot generation, which runs only on the holder. Without a
/// relay client an account-less install runs unleased until one is published (see
/// `follow_relay`); a machine that needs the lease (`pending`: enrolled or capability latched)
/// holds standby, or provisional per the boot rule, until then. `serve` answers control.sock
/// for the running slot. Returns the lease and relay followers.
pub async fn start_opened<C, R, B, Fut, S>(
    launch: HubLaunch,
    stopped: bool,
    relay_published: tokio::sync::watch::Receiver<u64>,
    mut relay: R,
    mut bind: B,
    pending: Option<Arc<PendingLease>>,
    serve: S,
) -> [tokio::task::JoinHandle<()>; 2]
where
    C: Send + 'static,
    R: FnMut() -> Option<C> + Send + 'static,
    B: FnMut(
            C,
            tokio::sync::watch::Sender<bool>,
            Option<crate::daemon::supervisor_lease_client::LiveGrant>,
        ) -> Fut
        + Send
        + 'static,
    Fut: std::future::Future<Output = (Arc<dyn LeaseGate>, tokio::task::JoinHandle<()>)>
        + Send
        + 'static,
    S: FnOnce(Arc<tokio::sync::Mutex<Option<Generation>>>, HubLaunch) + Send,
{
    let (wanted, lease_decisions) = tokio::sync::watch::channel(false);
    let bound = match (relay(), pending) {
        (Some(client), _) => Some(bind(client, wanted.clone(), None).await),
        (None, Some(pending)) => {
            // Enrolled or capability-latched: never a generation unleased. Standby (or
            // Provisional once the boot wait passed, per the provisional rule) until a relay
            // client is published; `follow_relay` then aborts the wait and binds the client.
            let gate: Arc<dyn LeaseGate> = pending.clone();
            install_holder_gate(Some(Arc::clone(&gate)));
            let boot_wait = provisional_after_boot_wait(pending, wanted.clone());
            let wait = ferryx_foundation::task::spawn(async move {
                tokio::join!(boot_wait, retry_unsent_lines_without_client());
            });
            BOOT_TASKS.track(&wait);
            Some((gate, wait))
        }
        (None, None) => {
            // Account-less install: unleased (fence 0) until a relay is published.
            install_holder_gate(None);
            None
        }
    };
    // Autonomy first: the panel sources, the rule store and the engine's session tools exist
    // before any generation (or the engine) can use them.
    panel_autonomy::install(&launch).await;
    let lease = bound.as_ref().map(|(gate, _)| Arc::clone(gate));
    set_lease_gate(lease.clone());
    let standby = lease.as_ref().is_some_and(|lease| !lease.allows_hub());
    // Before anything sends: the self-check line, cron and the boot flush use chat tokens.
    chat_tokens::start(Arc::clone(launch.server.remote_state())).await;
    // Before the boot generation's flush, so a line an earlier outcome left queued is
    // cancelled rather than posted late.
    launch.effects.self_check(&launch).await;
    // Cron runs on every lease role; only the generation below waits for the lease.
    launch.effects.start_cron(&launch).await;
    let running = boot_hub(&launch, stopped, lease.as_deref()).await;
    let follower = ferryx_foundation::task::spawn(follow_lease(
        lease_decisions,
        Arc::clone(&running),
        promote_generation,
    ));
    let bind_wanted = wanted.clone();
    let relays = ferryx_foundation::task::spawn(follow_relay(
        relay_published,
        relay,
        move |client: C, carried| bind(client, bind_wanted.clone(), carried),
        bound,
        wanted,
    ));
    serve(running, launch);
    if standby {
        tracing::info!("ferryx hub is on standby: another machine holds the supervisor lease");
    } else if stopped {
        tracing::info!("ferryx hub stayed stopped until hub start (or FERRYX_HUB=on)");
    } else {
        tracing::info!("ferryx hub is up");
    }
    [follower, relays]
}

/// Whether the hub HTTP listener is bound, for `hub status`. The guard clears it when the
/// listener task ends or is aborted by `hub stop`.
pub static HTTP_BOUND: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub struct HttpBound;

impl HttpBound {
    pub fn mark() -> Self {
        HTTP_BOUND.store(true, std::sync::atomic::Ordering::SeqCst);
        Self
    }
}

impl Drop for HttpBound {
    fn drop(&mut self) {
        HTTP_BOUND.store(false, std::sync::atomic::Ordering::SeqCst);
    }
}

pub async fn live_hub(
    running: bool,
    config: &HubConfig,
    lease: ferryx_hub::control::LiveLease,
    pool: &ferryx_hub::goals::SqlitePool,
) -> ferryx_hub::control::LiveHub {
    let channels =
        ferryx_hub::chat::adapter::health_of_all(&ferryx_hub::chat::adapter::HealthProbe {
            pool,
            running,
            config,
        })
        .await;
    ferryx_hub::control::LiveHub {
        running,
        http_addr: config
            .tracker_addr
            .clone()
            .unwrap_or_else(|| "127.0.0.1:9119".into()),
        http_bound: running && HTTP_BOUND.load(std::sync::atomic::Ordering::SeqCst),
        channels,
        version: env!("CARGO_PKG_VERSION").to_owned(),
        lease: Some(lease),
    }
}

#[cfg(all(test, unix))]
mod upgrade_tests {
    use super::*;

    /// A database an earlier build migrated: everything but the cut-over's record.
    async fn pending(dir: &std::path::Path) -> std::path::PathBuf {
        let path = dir.join("hub.sqlite");
        let pool = ferryx_hub::storage::connect_for_hub(&path).await.unwrap();
        sqlx::query("DELETE FROM _sqlx_migrations WHERE version = 980")
            .execute(&pool)
            .await
            .unwrap();
        ferryx_hub::storage::close_fully(&pool).await;
        path
    }

    #[tokio::test]
    async fn may_convert_refuses_while_another_hub_answers_the_control_socket() {
        let dir = tempfile::tempdir().unwrap();
        let database = pending(dir.path()).await;
        let control = dir.path().join("control.sock");
        let listener = std::os::unix::net::UnixListener::bind(&control).unwrap();

        let refused = may_convert(&database, &control).await.unwrap_err();
        assert!(refused.starts_with(ferryx_hub::storage::HUB_UPGRADE_PENDING));

        drop(listener);
        may_convert(&database, &control).await.unwrap();
    }

    #[tokio::test]
    async fn retry_refused_open_ends_only_once_nothing_is_left_to_convert() {
        let dir = tempfile::tempdir().unwrap();
        let database = pending(dir.path()).await;
        let hour = std::time::Duration::from_secs(3600);
        tokio::time::pause();
        let idle = |_: bool| async {};
        let absent = dir.path().join("absent.sqlite");
        tokio::time::timeout(hour, retry_refused_open(absent, idle))
            .await
            .expect("nothing to convert");

        tokio::time::timeout(hour, retry_refused_open(database, idle))
            .await
            .expect_err("still to be converted");
    }

    #[tokio::test]
    async fn retry_refused_open_tries_again_after_an_open_that_failed_otherwise() {
        let dir = tempfile::tempdir().unwrap();
        let database = pending(dir.path()).await;
        let _ = note_open(Err("disk I/O error".to_owned()));
        let (tried, mut tries) = tokio::sync::mpsc::unbounded_channel();
        tokio::time::pause();
        let retry = tokio::spawn(retry_refused_open(database, move |retry_now| {
            let tried = tried.clone();
            async move { tried.send(retry_now).unwrap() }
        }));

        let hour = std::time::Duration::from_secs(3600);
        for _ in 0..2 {
            let retry_now = tokio::time::timeout(hour, tries.recv()).await.unwrap();
            assert_eq!(retry_now, Some(false));
        }
        retry.abort();
        let _ = note_open(Ok(()));
    }

    #[tokio::test]
    async fn may_convert_treats_a_database_it_cannot_probe_as_pending() {
        let dir = tempfile::tempdir().unwrap();
        let database = dir.path().join("hub.sqlite");
        std::fs::write(&database, [b'x'; 4096]).unwrap();
        let control = dir.path().join("control.sock");
        let _listener = std::os::unix::net::UnixListener::bind(&control).unwrap();

        assert!(pending_upgrade(&database).await);
        let refused = may_convert(&database, &control).await.unwrap_err();
        assert!(refused.starts_with(ferryx_hub::storage::HUB_UPGRADE_PENDING));
    }
}
