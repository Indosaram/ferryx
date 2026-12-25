use super::*;

/// The holder's Slack wait after a takeover, zero without a lease client.
pub(super) fn takeover_wait() -> std::time::Duration {
    lease_gate().map_or(std::time::Duration::ZERO, |lease| lease.takeover_wait())
}

/// Spawns `future` once the previous holder's lease deadline (+5s) has passed on this
/// machine's monotonic clock, so the Slack socket and backfill and the Discord gateway of a new
/// holder never overlap the old holder's. The wait is read from the lease now, at spawn.
#[cfg(any(
    feature = "hub-slack",
    feature = "hub-discord",
    feature = "hub-telegram",
    test
))]
pub(super) fn spawn_after_takeover<F>(future: F) -> tokio::task::JoinHandle<F::Output>
where
    F: std::future::Future + Send + 'static,
    F::Output: Send + 'static,
{
    ferryx_foundation::task::spawn(ferryx_hub::running_bot::carry(
        ferryx_hub::holder::after_takeover(takeover_wait(), future),
    ))
}

/// The Discord gateway's spawn: like Slack's, a new holder connects only after the previous
/// holder's lease deadline (+5s), so two gateways of one bot never run at once.
#[cfg(any(feature = "hub-discord", test))]
pub(super) fn spawn_discord_gateway<F>(future: F) -> tokio::task::JoinHandle<F::Output>
where
    F: std::future::Future + Send + 'static,
    F::Output: Send + 'static,
{
    spawn_after_takeover(future)
}

/// The Telegram connector's spawn: like Discord's, a new holder polls only after the previous
/// holder's lease deadline (+5s), so two pollers of one bot never run at once (Telegram would
/// answer one of them with HTTP 409). One per hub generation; the generation's end aborts it.
#[cfg(any(feature = "hub-telegram", test))]
pub(super) fn spawn_telegram_poller<F>(future: F) -> tokio::task::JoinHandle<F::Output>
where
    F: std::future::Future + Send + 'static,
    F::Output: Send + 'static,
{
    spawn_after_takeover(future)
}

/// The owner a hub generation runs the Telegram connector for: only with a bot token and the
/// owner's numeric user id. Without a token Telegram is simply off (nothing is logged); a
/// token without an owner is reported by `hub status`.
#[cfg(any(feature = "hub-telegram", test))]
pub(super) fn telegram_owner_to_serve(token_present: bool, owner: Option<&str>) -> Option<String> {
    if !token_present {
        return None;
    }
    owner.and_then(ferryx_hub::config::telegram_owner_from)
}

#[cfg(any(feature = "hub-telegram", test))]
pub(super) const TELEGRAM_OWNER_KEY: &str = "FERRYX_HUB_TELEGRAM_OWNER";
const KIBITZER_DEADLINE: std::time::Duration = std::time::Duration::from_secs(5 * 60);
const BRIEF_DEADLINE: std::time::Duration = std::time::Duration::from_secs(2 * 60);

/// `config_owner` is the hub config's owner as the daemon opened it.
pub(super) async fn telegram_setup(config_owner: Option<String>) -> TelegramSetup {
    #[cfg(feature = "hub-telegram")]
    {
        ferryx_hub::running_bot::spawn_blocking(ferryx_foundation::task::boxed_job(move || {
            TelegramSetup {
                // A withheld token is still configured: the connector waits for the gate.
                token: ferryx_hub::chat::telegram::bot_token().is_some()
                    || ferryx_hub::config::configured_secret(ferryx_hub::chat::telegram::TOKEN_KEY)
                        .is_some(),
                owner: telegram_owner_now(
                    // The daemon environment names the owner of `default` alone.
                    ferryx_hub::hub_env::process_setting(TELEGRAM_OWNER_KEY),
                    &ferryx_hub::hub_env::read_file_env(),
                    config_owner.as_deref(),
                ),
            }
        }))
        .await
        .unwrap_or_default()
    }
    #[cfg(not(feature = "hub-telegram"))]
    {
        let _ = config_owner;
        TelegramSetup::default()
    }
}

/// The owner id in the order the hub config reads it: the daemon environment, then the hub env
/// file as it is on disk now, then the config the daemon opened with. Only a numeric id counts.
#[cfg(any(feature = "hub-telegram", test))]
pub(super) fn telegram_owner_now(
    process: Option<String>,
    file: &std::collections::BTreeMap<String, String>,
    config: Option<&str>,
) -> Option<String> {
    process
        .as_deref()
        .and_then(ferryx_hub::config::telegram_owner_from)
        .or_else(|| {
            file.get(TELEGRAM_OWNER_KEY)
                .and_then(|id| ferryx_hub::config::telegram_owner_from(id))
        })
        .or_else(|| config.and_then(ferryx_hub::config::telegram_owner_from))
}

/// The Telegram connector a hub generation serves with `setup`, or none: without a token
/// nothing is built and nothing is logged; a token without an owner is warned about once per
/// generation (and reported by `hub status`).
#[cfg(feature = "hub-telegram")]
pub(super) fn telegram_connector(
    launch: &HubLaunch,
    setup: &TelegramSetup,
) -> Option<ferryx_hub::chat::telegram::Telegram> {
    let Some(owner) = telegram_owner_to_serve(setup.token, setup.owner.as_deref()) else {
        if setup.token {
            tracing::warn!(
                "a Telegram bot token is set but FERRYX_HUB_TELEGRAM_OWNER is not; the Telegram connector stays off"
            );
        }
        return None;
    };
    let control: Arc<dyn ferryx_hub::agent_control::AgentControl> = launch.bridge.clone();
    Some(ferryx_hub::chat::telegram::Telegram::new(
        launch.hub.pool.clone(),
        control,
        &owner,
        ferryx_hub::chat::telegram::Engine::Installed,
    ))
}

/// The supervisor runtime a request served outside the generation's tasks writes through: the
/// running generation's, so its writes wake that generation's dispatcher and scheduler and
/// reach its views. With no generation running, one nothing listens to: the write is durable
/// and the next generation's start-up scan and rescans read it.
pub(super) fn generation_runtime() -> Arc<ferryx_hub::supervisor::SupervisorRuntime> {
    slot_get(&SUPERVISOR_RUNTIME).unwrap_or_else(ferryx_hub::supervisor::SupervisorRuntime::current)
}

impl Generation {
    /// Aborts the generation's tasks and waits for them to end, so a following start
    /// reconciles only after the predecessor dispatcher stopped. On every platform: a setup
    /// restart, a lease stand-down and `hub stop` end the generation before the next starts.
    /// Once its tasks ended, what it installed for the process goes with it: the paired-lane
    /// transport, the dispatcher's fence gate, the Slack turn config and its supervisor runtime as
    /// the requests' one.
    pub(super) async fn end(self) {
        if let Some(mhc) = &self.mhc_supervisor {
            mhc.begin_stop();
        }
        self.supervisor.cancel_generation();
        let cancelled = ferryx_hub::supervisor_chat::cancel::cancel_all_active();
        if !ferryx_hub::supervisor_chat::drain_in_flight_turns(std::time::Duration::from_secs(5))
            .await
        {
            tracing::warn!(
                cancelled,
                "supervisor chat in-flight turns did not finish draining within 5s during generation teardown"
            );
        }
        for task in &self.tasks {
            task.abort();
        }
        for task in self.tasks {
            let _ = task.await;
        }
        // Only what this generation installed: a generation started while this one was
        // still ending (a lease promotion) keeps its own transport and fence gate.
        if let Some(paired) = &self.installed.paired {
            ferryx_hub::paired_lane::clear_if(paired);
        }
        if let Some(mine) = &self.installed.fence_gate {
            if slot_get(&FENCE_GATE).is_some_and(|current| Arc::ptr_eq(&current, mine)) {
                slot_set(&FENCE_GATE, None);
            }
        }
        #[cfg(feature = "hub-discord")]
        ferryx_hub::discord_voice::end_calls().await;
        #[cfg(feature = "hub-slack")]
        if let Some(mine) = &self.installed.slack_turns {
            ferryx_hub::chat::slack_turn::clear_if(mine);
        }
        if slot_get(&SUPERVISOR_RUNTIME).is_some_and(|current| current.id() == self.supervisor.id())
        {
            slot_set(&SUPERVISOR_RUNTIME, None);
        }
        ferryx_hub::supervisor::SupervisorRuntime::clear_current(self.supervisor.id());
        ferryx_hub::supervisor::core_agent::stop(self.supervisor.id()).await;
        if let Some(mhc) = self.mhc_supervisor {
            if tokio::time::timeout(std::time::Duration::from_secs(2), mhc.stop_engine())
                .await
                .is_err()
            {
                tracing::warn!(
                    "mhc supervisor engine did not finish stopping within 2s during generation teardown"
                );
            }
        }
    }
}

/// The supervisor's dispatcher for this hub generation. It drains committed ready intents at
/// start (the startup drain), then on every in-process admission wake and on a bounded rescan
/// that picks up admissions committed by `ferryx-cli mcp`. Only this daemon transmits: the
/// MCP process has no observer and only admits. `idle` is the observer loop's ledger of idle
/// readings, read after each committed start.
pub(super) fn spawn_supervisor_dispatcher(
    launch: &HubLaunch,
    supervisor: &Arc<ferryx_hub::supervisor::SupervisorRuntime>,
    idle: Arc<ferryx_hub::supervisor::receipts::IdleLedger>,
    mut converted: tokio::sync::watch::Receiver<bool>,
    agent_host: Option<Arc<dyn ferryx_hub::supervisor::orchestration::AgentHost>>,
) -> tokio::task::JoinHandle<()> {
    // Each generation is one holder term: its fence reaches every daemon before a dispatch.
    let fence_gate = crate::agent_control::fence::dispatcher_fence_gate(
        launch.bridge.client.clone(),
        launch.bridge.gateway.clone(),
    );
    slot_set(&FENCE_GATE, Some(Arc::clone(&fence_gate)));
    let mut dispatcher = ferryx_hub::supervisor::dispatcher::Dispatcher::new(
        launch.hub.pool.clone(),
        Arc::clone(supervisor),
        launch.bridge.clone(),
        launch.bridge.clone(),
        ferryx_hub::agent_control::LOCAL_HOST_ID,
    )
    .with_idle_ledger(idle)
    .with_fence_gate(fence_gate)
    .with_resource_probe(Arc::new(lane_launch::DaemonResourceProbe));
    // Without a harness host, goals keep launching in panes.
    if let Some(host) = agent_host {
        let mut queue = ferryx_hub::supervisor::run_queue::RunQueue::new(
            launch.hub.pool.clone(),
            Arc::clone(supervisor),
            host,
        );
        if let Some(autonomy) = panel_autonomy::installed_for(&launch.hub) {
            queue = queue.with_prompt_gate(autonomy.gate());
        }
        ferryx_hub::supervisor::owner_commands::install_run_queue(queue.clone());
        dispatcher = dispatcher.with_run_queue(queue);
    }
    // Lanes on a paired host are launched, checked and overseen through that host.
    ferryx_hub::paired_lane::install(Arc::new(paired_lane::PairedLanes(launch.bridge.clone())));
    let wake = supervisor.dispatch_wake();
    ferryx_foundation::task::spawn(ferryx_hub::running_bot::carry(async move {
        // Not before the generation's startup conversion finished (bounded by its drain). A
        // conversion task that ended without a word (the generation is stopping) frees it too.
        let _ = converted.wait_for(|done| *done).await;
        dispatcher.run(wake).await;
    }))
}

/// The supervisor's wake scheduler for this hub generation: dependency, settle, deadline,
/// owner and report wakes, decided by durable state checks before any judgment, so no model
/// runs while a goal waits. It recovers pending wakes and the state-event cursor at start.
/// `judge_pool` is the pool the completion judge records into, passed in because the judge's
/// process-wide default pool (`ferryx_hub::judge::install_pool`) is installed later in the
/// generation.
pub(super) fn spawn_supervisor_wakes(
    launch: &HubLaunch,
    supervisor: &Arc<ferryx_hub::supervisor::SupervisorRuntime>,
    judge_pool: ferryx_hub::goals::SqlitePool,
    agent_host: Option<Arc<dyn ferryx_hub::supervisor::orchestration::AgentHost>>,
) -> tokio::task::JoinHandle<()> {
    let pool = launch.hub.pool.clone();
    // Settled runs are verified from their durable receipts: the deterministic state moves,
    // then the contract's assessment and blind convergence check on fresh evidence.
    // Without a pool the configured supervisor budget is not enforced and no judge_calls rows
    // are written.
    let judge = std::sync::Arc::new(
        ferryx_hub::judge::Judge::from_config(ferryx_hub::judge::typesafe_from_env())
            .with_pool(judge_pool),
    );
    let mut driver = ferryx_hub::supervisor::completion::CompletionDriver::new(
        pool.clone(),
        Arc::clone(supervisor),
        judge,
        launch.bridge.clone(),
        ferryx_hub::agent_control::LOCAL_HOST_ID,
    );
    if let Some(host) = agent_host {
        driver = driver.with_agent_host(host);
    }
    let handler = std::sync::Arc::new(ferryx_hub::supervisor::completion::CompletionHandler::new(
        pool.clone(),
        driver,
    ));
    let scheduler =
        ferryx_hub::supervisor::wakes::WakeScheduler::new(pool, Arc::clone(supervisor), handler);
    ferryx_foundation::task::spawn(ferryx_hub::running_bot::carry(
        scheduler.run(supervisor.wake_signal()),
    ))
}

/// Settles every done claim when its objection window closes, whether or not the lane has a
/// supervisor goal: it sleeps until the earliest `claim_objection_until` and is woken by a claim.
pub(super) fn spawn_claim_due_driver(
    launch: &HubLaunch,
    supervisor: &Arc<ferryx_hub::supervisor::SupervisorRuntime>,
) -> tokio::task::JoinHandle<()> {
    let stopper: std::sync::Arc<dyn ferryx_hub::lanes::settle_stop::SessionStopper> =
        std::sync::Arc::new(ferryx_hub::lanes::settle_stop::AgentControlStopper(
            launch.bridge.clone(),
        ));
    let driver = ferryx_hub::lanes::settle_driver::DueDriver::new(
        launch.hub.pool.clone(),
        Arc::clone(supervisor),
        Some(stopper),
    );
    ferryx_foundation::task::spawn(ferryx_hub::running_bot::carry(
        driver.run(supervisor.due_signal()),
    ))
}

/// Re-arms the owner answer obligations a stop left open: every `owner_answer_obligations` row
/// still unanswered and inside its reminder window gets its holding-line timer again, with a
/// notifier for its own adapter, so an owner whose answer was cut off by a restart is told the
/// hub is still on it instead of being silently dropped. A request whose turn was cut off or
/// failed also runs again (`obligations::resume_forever`). Runs as this generation's task, so a
/// stand-down ends the timers with the generation.
pub(super) fn spawn_supervisor_obligation_recovery(
    launch: &HubLaunch,
) -> tokio::task::JoinHandle<()> {
    let pool = launch.hub.pool.clone();
    let control: Arc<dyn ferryx_hub::agent_control::AgentControl> = launch.bridge.clone();
    ferryx_foundation::task::spawn(ferryx_hub::running_bot::carry(async move {
        let resuming = ferryx_hub::supervisor::obligations::resume_forever(pool.clone(), control);
        tokio::join!(rearm_owner_timers(&pool), resuming);
    }))
}

async fn rearm_owner_timers(pool: &ferryx_hub::goals::SqlitePool) {
    match rearm_owner_obligations(pool).await {
        Ok(mut timers) => {
            if !timers.is_empty() {
                tracing::info!(
                    rearmed = timers.len(),
                    "pending owner answer obligations were re-armed"
                );
            }
            // Own the timers until they finish: ending this task drops the set and aborts them.
            while timers.join_next().await.is_some() {}
        }
        Err(error) => {
            tracing::warn!(%error, "pending owner answer obligations were not re-armed")
        }
    }
}

/// [`spawn_supervisor_obligation_recovery`] without the generation task, so the start-up re-arm
/// is exercisable against a real pool: returns the set owning every re-armed timer.
pub(super) async fn rearm_owner_obligations(
    pool: &ferryx_hub::goals::SqlitePool,
) -> ferryx_hub::error::Result<tokio::task::JoinSet<()>> {
    // Every surface's holding and progress lines go back where the request came from: a Slack
    // thread, a Discord channel, a Telegram chat, or the shared app transcript.
    let notifier: std::sync::Arc<dyn ferryx_hub::supervisor::obligations::ObligationNotifier> =
        std::sync::Arc::new(ferryx_hub::supervisor::obligations::OwnerChatNotifier(
            pool.clone(),
        ));
    ferryx_hub::supervisor::obligations::reconstruct_pending_obligations(pool, notifier).await
}

/// The supervisor's recovery scheduler for this hub generation: it watches the fleet for
/// upstream errors, quota stops and stalls. Without an installed autonomy service there is
/// nothing to run. The scheduler reads the owner's persisted pause itself, through the
/// decision gate, on every tick.
pub(super) fn spawn_supervisor_recovery(_launch: &HubLaunch) -> tokio::task::JoinHandle<()> {
    let scheduler = panel_autonomy::recovery();
    ferryx_foundation::task::spawn(ferryx_hub::running_bot::carry(async move {
        let Some(scheduler) = scheduler else {
            return;
        };
        scheduler.run(std::time::Duration::from_secs(15)).await;
    }))
}

/// Lane oversight, the one silence system of every supervised lane (dispatched or handed
/// over): reminders at 10 and 20 quiet minutes while the agent is idle, one stall alert at 40,
/// the stuck rule and ceiling holds, for lanes whose backend has typed agent events and can be
/// held. Quiet is measured from the last new evidence a worker reported through `lane_report`.
pub(super) fn spawn_lane_oversight(
    launch: &HubLaunch,
    supervisor: &Arc<ferryx_hub::supervisor::SupervisorRuntime>,
) -> tokio::task::JoinHandle<()> {
    let control: Arc<dyn ferryx_hub::agent_control::AgentControl> = launch.bridge.clone();
    ferryx_foundation::task::spawn(ferryx_hub::running_bot::carry(
        ferryx_hub::lanes::oversight::serve(
            launch.hub.pool.clone(),
            Arc::clone(supervisor),
            control,
        ),
    ))
}

/// Forwards the generation's goal-change announcements ([`ferryx_hub::supervisor::changes`]) to
/// the desktop and phone Supervisor views as `supervisor_changed {goalId}`, so a goal the
/// dispatcher, a worker receipt or the wake scheduler moved is refetched without an owner
/// action. A lagged forwarder sends one `{lagged: true}` change: the views refetch everything.
pub(super) fn spawn_supervisor_change_forwarder(
    launch: &HubLaunch,
    supervisor: &ferryx_hub::supervisor::SupervisorRuntime,
) -> tokio::task::JoinHandle<()> {
    use tokio::sync::broadcast::error::RecvError;
    let state = Arc::clone(launch.server.remote_state());
    let mut changes = supervisor.changes().subscribe();
    ferryx_foundation::task::spawn(ferryx_hub::running_bot::carry(async move {
        loop {
            let payload = match changes.recv().await {
                Ok(goal_id) => json!({ "goalId": goal_id }),
                Err(RecvError::Lagged(_)) => json!({ "lagged": true }),
                Err(RecvError::Closed) => break,
            };
            crate::remote::server::agent_control_service::publish_supervisor_changed(
                &state, payload,
            );
        }
    }))
}

/// Supervisor chat in a new generation (only the holder or an unleased daemon runs one): stamps
/// turns with this machine's lease id, marks turns a dead generation left running as failed,
/// takes the memory store the hub serves, and starts the chat event and push forwarders.
async fn chat_runtime_on_generation_open(
    launch: &HubLaunch,
    bot: &ferryx_hub::supervisor_home::SupervisorId,
    supervisor: &ferryx_hub::supervisor::SupervisorRuntime,
    tasks: &mut Vec<tokio::task::JoinHandle<()>>,
) -> ferryx_hub::sync::MemoryStore {
    use ferryx_hub::supervisor_chat::ops;
    ops::install_machine_id(Some(super::lease_machine_id().await));
    match ops::fail_interrupted_turns(&launch.hub.pool).await {
        Ok(0) => {}
        Ok(marked) => tracing::info!(marked, "interrupted supervisor chat turns marked failed"),
        Err(failure) => {
            tracing::debug!(code = %failure.code, "interrupted supervisor chat turns not swept")
        }
    }
    let reap_pool = launch.hub.pool.clone();
    tasks.push(ferryx_foundation::task::spawn(ferryx_hub::running_bot::carry(async move {
        let mut interval = tokio::time::interval(std::time::Duration::from_secs(5 * 60));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        interval.tick().await;
        loop {
            interval.tick().await;
            match ferryx_hub::supervisor_chat::reap_stale_turns(&reap_pool).await {
                Ok(0) => {}
                Ok(reaped) => tracing::info!(reaped, "stale supervisor chat turns reaped"),
                Err(failure) => {
                    tracing::debug!(code = %failure.code, "stale supervisor chat turns not reaped")
                }
            }
        }
    })));
    let memory = super::memory_sync::on_generation_open(&launch.hub.pool, bot).await;
    tasks.push(super::chat_events::spawn(Arc::clone(
        launch.server.remote_state(),
    )));
    tasks.push(super::chat_push::spawn(
        launch.server.remote_state(),
        supervisor,
    ));
    memory
}

/// Daemon-side delivery callback wired into [`ferryx_hub::http::router_with_cron_deliverer`]
/// so loopback `POST /api/cron/runs/{run_id}/deliver` routes through [`post_cron_delivery`]
/// with `ack: None` (so `schedule::run_one_claimed` runs `ack_command` once).
struct DaemonCronDeliverer;

#[async_trait]
impl ferryx_hub::http::CronDeliverer for DaemonCronDeliverer {
    async fn deliver(&self, mut item: ferryx_hub::schedule::DueDelivery) -> ferryx_hub::Result<()> {
        item.ack = None;
        match post_cron_delivery(&item).await {
            None => Ok(()),
            Some(error) => Err(ferryx_hub::HubError::message(error)),
        }
    }
}

/// `supervisor` is this generation's supervisor state, created by the caller right before the
/// call: every task below acts in it, its bridge fences and re-checks sends with it, and it ends
/// with them (`Generation::end`).
pub(super) async fn spawn_generation(
    launch: &HubLaunch,
    supervisor: Arc<ferryx_hub::supervisor::SupervisorRuntime>,
) -> Generation {
    // Read once: everything this generation opens belongs to this bot.
    let bot = hosted_bot_or_default();
    let launch = &HubLaunch {
        bridge: Arc::new(
            launch
                .bridge
                .for_generation(&supervisor, launch.hub.pool.clone()),
        ),
        ..launch.clone()
    };
    slot_set(&SUPERVISOR_RUNTIME, Some(Arc::clone(&supervisor)));
    ferryx_hub::supervisor::SupervisorRuntime::install_current(&supervisor);
    let mut tasks = Vec::new();
    #[cfg(feature = "hub-discord")]
    {
        let control: std::sync::Arc<dyn ferryx_hub::agent_control::AgentControl> =
            launch.bridge.clone();
        ferryx_hub::voice_session::install(std::sync::Arc::new(
            ferryx_hub::voice_session::VoiceTurnContext {
                pool: launch.hub.pool.clone(),
                profiles: launch.profiles.clone(),
                meta_session_id: launch.meta_session_id.clone(),
                control,
            },
        ));
    }
    let mut events = launch.server.remote_state().agent_events.subscribe();
    let watch_bus = Arc::clone(&launch.server.remote_state().agent_events);
    let instance = watch_bus.instance().to_owned();
    let idle = Arc::new(ferryx_hub::supervisor::receipts::IdleLedger::default());
    let watch_idle = Arc::clone(&idle);
    let watch_hub = Arc::clone(&launch.hub);
    let watch_bridge = launch.bridge.clone();
    let watch_supervisor = Arc::clone(&supervisor);
    // The omo session poller reports omo panes (by omo session id, on every host), so the pane
    // observer leaves them to it instead of sending a second notice under the pane id.
    let omo_polled = ferryx_hub::sessions::omo_poll::enabled();
    tasks.push(ferryx_foundation::task::spawn(
        ferryx_hub::running_bot::carry(ferryx_hub::sessions::omo_poll::run(Arc::clone(
            &launch.hub,
        ))),
    ));
    // The generation's one-shot conversion from the legacy intake. `converted` turns true once it
    // finished; the dispatcher waits for it, and the observer stops clearing legacy turns then.
    let (conversion_done, converted) = tokio::sync::watch::channel(false);
    let watch_converted = converted.clone();
    tasks.push(ferryx_foundation::task::spawn(
        ferryx_hub::running_bot::carry(async move {
            let mut agents = std::collections::HashMap::new();
            let mut runs = std::collections::HashMap::new();
            let mut worked = std::collections::HashSet::new();
            // Subscribed above, before this sweep: an idle reading that ended a supervisor run or a
            // legacy turn while no hub generation was listening (a hub stop and start under a
            // running daemon) still settles it, and a pane already working is remembered. A reading
            // published after the subscription is also seen by the loop; a second settle is a no-op.
            sweep_latest(
                &watch_hub.pool,
                &mut worked,
                &watch_converted,
                watch_bus.snapshot(),
                |latest| {
                    settle_pty_run(
                        &watch_hub.pool,
                        &watch_supervisor,
                        &watch_idle,
                        &instance,
                        latest,
                    );
                },
            )
            .await;
            loop {
                match events.recv().await {
                    Ok(observation) => {
                        let settles = settles_of(&mut worked, &observation);
                        if settles.pty_run {
                            // The idle reading after a supervisor run's start reading settles it.
                            settle_pty_run(
                                &watch_hub.pool,
                                &watch_supervisor,
                                &watch_idle,
                                &instance,
                                &observation,
                            );
                        }
                        if settles.legacy_turn {
                            settle_legacy_turn(
                                &watch_hub.pool,
                                &watch_converted,
                                observation.session_id.clone(),
                            );
                        }
                        let run = state_run(&mut runs, &observation);
                        if let Err(error) = on_agent_event(
                            &watch_hub,
                            watch_bridge.as_ref(),
                            &mut agents,
                            omo_polled,
                            run,
                            observation,
                        )
                        .await
                        {
                            tracing::debug!(%error, "hub observer event was not applied");
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                        // Readings were dropped, maybe an idle one that ends a run or a legacy turn:
                        // settle against the latest reading of every pane instead.
                        sweep_latest(
                            &watch_hub.pool,
                            &mut worked,
                            &watch_converted,
                            watch_bus.snapshot(),
                            |latest| {
                                settle_pty_run(
                                    &watch_hub.pool,
                                    &watch_supervisor,
                                    &watch_idle,
                                    &instance,
                                    latest,
                                );
                            },
                        )
                        .await;
                        continue;
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
        }),
    ));
    // Started after the observer above, which clears each legacy turn still running in a pane
    // when that pane settles and so ends the conversion's wait (bounded by LEGACY_TURN_DRAIN).
    // No worker is dispatched until it finished: a new worker never shares a cwd with a legacy
    // turn the conversion is still waiting for.
    let conversion_pool = launch.hub.pool.clone();
    tasks.push(ferryx_foundation::task::spawn(ferryx_hub::running_bot::carry(async move {
        if let Err(error) =
            ferryx_hub::supervisor::cutover::convert_at_startup(&conversion_pool, LEGACY_TURN_DRAIN).await
        {
            tracing::warn!(%error, "the legacy intake conversion did not finish; the next hub start retries it");
        }
        conversion_done.send_replace(true);
    })));
    // The harness host and the core conversation on it; a hub that cannot start them still runs,
    // and the core watchdog tells the owner.
    let data_dir = ferryx_hub::supervisor_home::supervisor_home_in(&home_dir(), &bot);
    let agent_host = match ferryx_hub::supervisor::core_agent::start(
        &launch.hub.pool,
        &data_dir,
        Arc::clone(&supervisor),
    )
    .await
    {
        Ok(host) => {
            super::install_orchestration_host(Arc::clone(&host));
            Some(host)
        }
        Err(error) => {
            tracing::error!(%error, "the supervisor core did not start");
            None
        }
    };
    tasks.push(spawn_supervisor_dispatcher(
        launch,
        &supervisor,
        idle,
        converted,
        agent_host.clone(),
    ));
    #[cfg_attr(not(feature = "hub-slack"), allow(unused_mut))]
    let mut installed = Installed {
        paired: ferryx_hub::paired_lane::installed_host(),
        fence_gate: slot_get(&FENCE_GATE),
        ..Installed::default()
    };
    tasks.push(spawn_supervisor_change_forwarder(launch, &supervisor));
    tasks.push(
        launch
            .server
            .remote_state()
            .spawn_goal_report_push(&supervisor),
    );
    tasks.push(spawn_supervisor_wakes(
        launch,
        &supervisor,
        launch.hub.pool.clone(),
        agent_host,
    ));
    tasks.push(spawn_claim_due_driver(launch, &supervisor));
    if let Some(autonomy) = panel_autonomy::installed_for(&launch.hub) {
        tasks.push(ferryx_foundation::task::spawn(
            ferryx_hub::running_bot::carry(panel_autonomy::supervise_sessions(
                Arc::clone(launch.server.remote_state()),
                autonomy,
            )),
        ));
    }
    tasks.push(spawn_supervisor_recovery(launch));
    tasks.push(spawn_lane_oversight(launch, &supervisor));
    tasks.push(spawn_supervisor_obligation_recovery(launch));
    let addr = launch
        .config
        .tracker_addr
        .clone()
        .unwrap_or_else(|| "127.0.0.1:9119".into());
    let memory = chat_runtime_on_generation_open(launch, &bot, &supervisor, &mut tasks).await;
    let bot_router = ferryx_hub::http::router_with_cron_deliverer(
        launch.hub.pool.clone(),
        memory,
        ferryx_hub::http::web_root(),
        Arc::new(DaemonCronDeliverer),
    );
    let registry = bot_runtime_registry();
    registry.set_http_router(&bot, bot_router.clone());
    let primary_scope = registry
        .scope_of(&bot)
        .unwrap_or_else(ferryx_hub::running_bot::BotScope::current);
    let router = build_multiplexed_http_router(&bot, primary_scope, bot_router, registry);
    tasks.push(ferryx_foundation::task::spawn(
        ferryx_hub::running_bot::carry(async move {
            // A draining predecessor may still hold the port; keep trying until it lets go.
            let listener =
                ferryx_hub::lifecycle::bind_tcp_with_retry(&addr, Default::default()).await;
            let _bound = HttpBound::mark();
            tracing::info!(%addr, "hub http listening");
            if let Err(error) = axum::serve(listener, router).await {
                tracing::warn!(%error, "hub http stopped");
            }
        }),
    ));
    // Each Slack turn owns a short-lived mhc stdio RPC child. There is no shared
    // app-server, token file, readiness probe, or supervisor restart loop.
    #[cfg(feature = "hub-slack")]
    if !launch.config.supervisor_pane
        && !matches!(
            ferryx_hub::hub_env::var("FERRYX_HUB_SLACK_TURNS")
                .ok()
                .as_deref()
                .map(str::trim),
            Some("0" | "off" | "false" | "no")
        )
    {
        let owner = launch.config.owner_slack_id.clone();
        // mhc_bin and from_env read the hub env file, and from_env creates the Slack workspace
        // root: off the async runtime threads.
        let armed = ferryx_hub::running_bot::spawn_blocking(ferryx_foundation::task::boxed_job(
            move || {
                let binary = ferryx_hub::meta::supervisor::mhc_bin();
                let config = ferryx_hub::chat::slack_turn::SlackTurnConfig::from_env(
                    &binary,
                    owner.as_deref(),
                );
                (binary, config)
            },
        ))
        .await;
        match armed {
            Ok((binary, config)) => {
                tracing::info!(
                    binary = %binary,
                    workspace = config.omo.workspace.is_some(),
                    idle_secs = config.omo.idle_timeout.as_secs(),
                    total_secs = config.omo.total_timeout.as_secs(),
                    "slack turn path is armed (mhc RPC)"
                );
                installed.slack_turns = Some(ferryx_hub::chat::slack_turn::install(config));
            }
            Err(error) => {
                tracing::warn!(%error, "the slack turn config was not read; slack turns stay off")
            }
        }
        // omo's startup sweep: claims a restart left pending are never re-run.
        match ferryx_hub::chat::report_claims::recover_stale(&launch.hub.pool).await {
            Ok(0) => {}
            Ok(swept) => tracing::info!(swept, "stale report claims marked unmeasurable"),
            Err(error) => tracing::warn!(%error, "stale report claims were not swept"),
        }
        // omo's missed-message backfill: answer what arrived while the hub was down, then
        // reconcile every few minutes. It reads with the bot token; Socket Mode is untouched.
        if let Some(config) = installed.slack_turns.clone() {
            if ferryx_hub::config::configured_secret("SLACK_APP_TOKEN").is_some() {
                // After a takeover the backfill waits out the old holder's lease like the socket.
                let pool = launch.hub.pool.clone();
                tasks.push(spawn_after_takeover(async move {
                    ferryx_hub::chat_gate::gate()
                        .supervise(
                            || vec![ferryx_hub::secret_from_env("SLACK_BOT_TOKEN")],
                            || {
                                ferryx_hub::chat::slack_backfill::run_forever(
                                    Arc::clone(&config),
                                    pool.clone(),
                                )
                            },
                        )
                        .await;
                }));
            }
        }
    }
    // The retained mhc supervisor engine: one owned `mhc --mode rpc --multi-session` stdio host
    // in `<data>/mhc-supervisor` with role-scoped sessions. Off unless FERRYX_HUB_MHC_SUPERVISOR
    // in the hub env file turns it on. Hub generations share the one process-wide instance;
    // each generation supervises it (launch, owned-exit watch, 5s..300s relaunch backoff).
    // Aborting the generation's tasks (hub stop, handover retirement) closes the engine's stdin
    // and kills it after a short grace; the next generation's supervise call re-enables it.
    // Upgrade path: an installation that resolves no mhc installs the pinned runtime once in
    // the background; then mhc's resolved models are recorded for the setup status.
    tasks.push(ferryx_foundation::task::spawn(
        ferryx_hub::running_bot::carry(setup::ensure_runtime_on_start(launch.hub.pool.clone())),
    ));
    // An installation set up before the hub knew its Slack owner moves its local owner identity
    // to the Slack owner, so the owner's Slack messages reach the supervisor after an upgrade.
    tasks.push(ferryx_foundation::task::spawn(
        ferryx_hub::running_bot::carry(setup::rekey_owner_on_start(
            launch.hub.pool.clone(),
            launch.config.owner_slack_id.clone(),
        )),
    ));
    // from_env reads the hub env file: off the async runtime threads.
    let mhc_config =
        match ferryx_hub::running_bot::spawn_blocking(ferryx_foundation::task::boxed_job(
            ferryx_hub::meta::mhc_profile::MhcProfileConfig::from_env,
        ))
        .await
        {
            Ok(config) => config,
            Err(error) => {
                tracing::warn!(%error, "the mhc supervisor engine config was not read");
                None
            }
        };
    let hosted_bot = match super::hosted_state() {
        super::HostedBot::Bot(_) => Some(bot.clone()),
        super::HostedBot::Unhosted => None,
        super::HostedBot::Unreadable(code) => {
            tracing::warn!(
                %code,
                "supervisors.json cannot be read; mhc supervisor engine stays off"
            );
            None
        }
    };
    let mhc_supervisor = mhc_config.zip(hosted_bot).map(|(config, bot)| {
        ferryx_hub::meta::mhc_supervisor::install_with(|| {
            let bot = bot.clone();
            let data_dir = ferryx_hub::hub_env::home_dir()
                .map(|home| ferryx_hub::supervisor_home::supervisor_home_in(&home, &bot))
                .unwrap_or_else(|| {
                    ferryx_hub::supervisor_home::supervisor_home_in(std::path::Path::new(""), &bot)
                });
            ferryx_hub::meta::mhc_supervisor::MhcSupervisor::new(
                ferryx_hub::meta::mhc_profile::MhcProfile::new(&data_dir, config)
                    .with_supervisor_id(bot),
                std::sync::Arc::new(ferryx_hub::meta::mhc_supervisor::ProcessLauncher::new()),
            )
        })
    });
    // Each conversation scope has exactly one work-tool handler, registered with the router:
    // the app conversation (`AppWorkTools`, independent of Slack), the hub's own events in the
    // system scope (`SystemWorkTools`), and the owner's Telegram, Discord and Slack chats
    // (`ChatWorkTools`, which acts only for the authenticated turn in flight). A scope with
    // no handler is refused.
    use ferryx_hub::supervisor::work_router::{WorkScopeKind, WorkToolRouter};
    let sessions = panel_autonomy::session_tools();
    let mut work_tools = ferryx_hub::supervisor::app_work::AppWorkTools::new(
        launch.hub.pool.clone(),
        Arc::clone(&supervisor),
    );
    let mut system_tools = ferryx_hub::supervisor::system_work::SystemWorkTools::new(
        launch.hub.pool.clone(),
        Arc::clone(&supervisor),
    );
    // Project wakes and briefs converse in their own scope with the hub-event tools.
    let mut assistant_tools = ferryx_hub::supervisor::assistant::AssistantWorkTools::new(
        launch.hub.pool.clone(),
        Arc::clone(&supervisor),
    );
    let mut supervisor_chat_tools =
        ferryx_hub::supervisor::app_work::SupervisorChatWorkTools::new(
            launch.hub.pool.clone(),
            Arc::clone(&supervisor),
        );
    if let Some(sessions) = &sessions {
        work_tools = work_tools.with_sessions(sessions.clone());
        system_tools = system_tools.with_sessions(sessions.clone());
        assistant_tools = assistant_tools.with_sessions(sessions.clone());
        supervisor_chat_tools = supervisor_chat_tools.with_sessions(sessions.clone());
    }
    let mut router = WorkToolRouter::default();
    router.register(WorkScopeKind::App, std::sync::Arc::new(work_tools));
    router.register(WorkScopeKind::System, std::sync::Arc::new(system_tools));
    router.register(
        WorkScopeKind::Assistant,
        std::sync::Arc::new(assistant_tools),
    );
    router.register(
        WorkScopeKind::SupervisorChat,
        std::sync::Arc::new(supervisor_chat_tools),
    );
    #[cfg(any(feature = "hub-telegram", feature = "hub-discord", feature = "hub-slack"))]
    {
        let mut chats = ferryx_hub::chat::telegram::ChatWorkTools::new(
            launch.hub.pool.clone(),
            Arc::clone(&supervisor),
        );
        if let Some(sessions) = &sessions {
            chats = chats.with_sessions(sessions.clone());
        }
        let chats = std::sync::Arc::new(chats);
        #[cfg(feature = "hub-telegram")]
        router.register(WorkScopeKind::Telegram, chats.clone());
        #[cfg(feature = "hub-discord")]
        router.register(WorkScopeKind::Discord, chats.clone());
        #[cfg(feature = "hub-slack")]
        router.register(WorkScopeKind::Slack, chats);
    }
    // Every conversation engine calls the same router: a core turn's tools and, when it is
    // configured, the mhc engine.
    let router: std::sync::Arc<dyn ferryx_hub::supervisor::work_call::WorkToolHandler> =
        std::sync::Arc::new(router);
    ferryx_hub::supervisor::core_tools::install(std::sync::Arc::clone(&router));
    if let Some(runtime) = &mhc_supervisor {
        tracing::info!(cwd = %runtime.profile().cwd().display(), "mhc supervisor engine is configured");
        // Every engine call (decision, convergence, conversation, ingest) is recorded with its
        // cause and usage in this hub's `supervisor_model_calls`.
        runtime.set_work_handler(router, Arc::clone(&supervisor));
        // An owner message that names a project gets its Project picture, live sessions read
        // from this computer and the paired hosts.
        runtime.set_fleet(Arc::new(panel_autonomy::FullFleet {
            state: Arc::clone(launch.server.remote_state()),
        }));
        // Bound with no await since the engine was configured, and before any connector of
        // this generation starts: a turn always takes this generation's runtime.
        runtime
            .set_usage_sink(launch.hub.pool.clone(), Arc::clone(&supervisor))
            .await;
        // What keeps the lead awake: an open lane, an open owner question, a waking message
        // nobody consumed. With nothing outstanding the lead sleeps after five idle minutes and
        // the next message relaunches it into the same sessions.
        runtime.set_lead_activity(std::sync::Arc::new(
            ferryx_hub::meta::mhc_supervisor::SqliteLeadActivity::new(launch.hub.pool.clone()),
        ));
        tasks.push(ferryx_foundation::task::spawn(
            ferryx_hub::running_bot::carry(runtime.clone().supervise()),
        ));
        // Owner memory seeding runs as this generation's task: only on
        // the lease holder, and a stand-down ends them with the generation.
        tasks.push(ferryx_foundation::task::spawn(
            ferryx_hub::running_bot::carry(setup::auto_setup(
                runtime.clone(),
                launch.hub.pool.clone(),
                Arc::clone(launch.server.remote_state()),
                home_dir(),
            )),
        ));
    }
    // Owner memory is kept up as this generation's task, whatever core runs: the retired
    // engine's memory is imported once, the agent-memory mirror and the digest run hourly.
    let (pool, pass_bot) = (launch.hub.pool.clone(), bot.clone());
    tasks.push(ferryx_foundation::task::spawn(
        ferryx_hub::running_bot::carry(async move {
            omo_memory::hourly(move || {
                let (pool, bot) = (pool.clone(), pass_bot.clone());
                async move { omo_memory::pass_if_wanted(&pool, home_dir(), &bot).await }
            })
            .await;
        }),
    ));
    // The cron scheduler and sockets run outside the generation, on every lease role
    // (`cron::start_cron`).
    #[cfg(feature = "hub-slack")]
    if ferryx_hub::config::configured_secret("SLACK_APP_TOKEN").is_some() {
        let owner = launch.config.owner_slack_id.clone().unwrap_or_default();
        let slack_bridge = launch.bridge.clone();
        let slack_profiles = launch.profiles.clone();
        let slack_meta = launch.meta_session_id.clone();
        let slack_pool = launch.hub.pool.clone();
        // Two sockets never overlap: a new holder opens Slack only after the previous holder's
        // lease deadline (+5s) passed on this machine's monotonic clock.
        let socket = move || {
            let (slack_bridge, slack_profiles) = (slack_bridge.clone(), slack_profiles.clone());
            let (slack_meta, slack_pool) = (slack_meta.clone(), slack_pool.clone());
            let owner = owner.clone();
            async move {
                let owner_for_frames = owner.clone();
                if let Err(error) = ferryx_hub::chat::slack::connect_socket_mode(move |text| {
                    let bridge = slack_bridge.clone();
                    let profiles = slack_profiles.clone();
                    let meta = slack_meta.clone();
                    let owner = owner_for_frames.clone();
                    let pool = slack_pool.clone();
                    async move {
                        if let Err(error) = ferryx_hub::chat::slack::apply_frame_with(
                            &text,
                            &owner,
                            &meta,
                            &profiles,
                            bridge.as_ref(),
                            Some(&pool),
                            ferryx_hub::hub_env::var("SLACK_BOT_USER_ID")
                                .ok()
                                .as_deref(),
                        )
                        .await
                        {
                            tracing::warn!(%error, "slack frame was not applied");
                        }
                    }
                })
                .await
                {
                    tracing::warn!(%error, "slack socket mode stopped");
                }
            }
        };
        tasks.push(spawn_after_takeover(async move {
            let tokens = || {
                vec![
                    ferryx_hub::secret_from_env("SLACK_APP_TOKEN"),
                    ferryx_hub::secret_from_env("SLACK_BOT_TOKEN"),
                ]
            };
            ferryx_hub::chat_gate::gate()
                .supervise(tokens, socket)
                .await;
        }));
    }
    #[cfg(feature = "hub-discord")]
    if ferryx_hub::config::configured_secret("DISCORD_BOT_TOKEN").is_some()
        && !ferryx_hub::chat::discord::enabled()
    {
        tracing::info!("discord is off (set FERRYX_HUB_DISCORD=1 to enable it)");
    }
    #[cfg(feature = "hub-discord")]
    if ferryx_hub::chat::discord::enabled()
        && ferryx_hub::config::configured_secret("DISCORD_BOT_TOKEN").is_some()
    {
        let discord_owner = launch.config.owner_discord_id.clone().unwrap_or_default();
        let discord_bridge = launch.bridge.clone();
        let discord_profiles = launch.profiles.clone();
        let discord_meta = launch.meta_session_id.clone();
        let discord_pool = launch.hub.pool.clone();
        let gateway = move || {
            let (discord_bridge, discord_profiles) =
                (discord_bridge.clone(), discord_profiles.clone());
            let (discord_meta, discord_pool) = (discord_meta.clone(), discord_pool.clone());
            let discord_owner = discord_owner.clone();
            async move {
                if let Err(error) = ferryx_hub::chat::discord::connect_gateway(move |frame| {
                let bridge = discord_bridge.clone();
                let profiles = discord_profiles.clone();
                let meta = discord_meta.clone();
                let pool = discord_pool.clone();
                let owner = discord_owner.clone();
                async move {
                    if let Ok(ferryx_hub::chat::discord::DiscordDispatch::Inbound(inbound)) =
                        ferryx_hub::chat::discord::handle_dispatch(&frame)
                    {
                        if let Err(error) =
                            ferryx_hub::inbox_watch::note_gateway(&pool, &inbound, &owner).await
                        {
                            tracing::warn!(%error, "discord message was not recorded for the inbox");
                        }
                    }
                    if let Err(error) = ferryx_hub::chat::discord::apply_dispatch(&pool, &frame, &meta, &owner, &profiles, bridge.as_ref()).await {
                        tracing::warn!(%error, "discord frame was not applied");
                    }
                }
            })
            .await
            {
                tracing::warn!(%error, "discord gateway stopped");
            }
            }
        };
        tasks.push(spawn_discord_gateway(async move {
            let tokens = || vec![ferryx_hub::chat::discord::bot_token()];
            ferryx_hub::chat_gate::gate()
                .supervise(tokens, gateway)
                .await;
        }));
    }
    #[cfg(feature = "hub-telegram")]
    {
        let setup = telegram_setup(launch.config.owner_telegram_id.clone()).await;
        if telegram_connector(launch, &setup).is_some() {
            let armed = Arc::new((launch.clone(), setup));
            tasks.push(spawn_telegram_poller(async move {
                let tokens = || vec![ferryx_hub::chat::telegram::bot_token()];
                let connector = || {
                    let armed = Arc::clone(&armed);
                    async move {
                        if let Some(telegram) = telegram_connector(&armed.0, &armed.1) {
                            telegram.serve().await;
                        }
                    }
                };
                ferryx_hub::chat_gate::gate()
                    .supervise(tokens, connector)
                    .await;
            }));
        }
    }
    if ferryx_hub::inbox_watch::inbox_enabled() {
        // The inbox reads mail from this daemon's mail backend.
        ferryx_hub::inbox_mail::install(Box::new(crate::daemon::mail_service::HubMailSource));
        let inbox_pool = launch.hub.pool.clone();
        tasks.push(ferryx_foundation::task::spawn(
            ferryx_hub::running_bot::carry(async move {
                if let Err(error) = ferryx_hub::inbox_watch::spawn(inbox_pool).await {
                    tracing::warn!(%error, "inbox watchers stopped");
                }
            }),
        ));
    }
    // omo-gateway's lead is the owner's Slack DM session, not a lane name: action-loop items,
    // owner alerts and cron problems queued for "meta" were never delivered.
    // There is no built-in owner: without one (HubConfig::load logged the config error) the
    // owner DM cannot be found or opened, so the lead is OMON_LANE_DEFAULT_LEAD or the fallback.
    let lead_fallback = launch
        .config
        .meta_session_id
        .clone()
        .unwrap_or_else(|| "meta".into());
    // The lead is the owner DM on the home platform: a Discord owner DMs by user id exactly as a
    // Slack owner does, and passing the Slack id on a Discord hub would address nobody.
    let home_platform = ferryx_hub::config::home_platform(launch.config.home_platform.as_deref());
    let lead_owner = match home_platform {
        "discord" => launch.config.owner_discord_id.clone(),
        "telegram" => launch.config.owner_telegram_id.clone(),
        _ => launch.config.owner_slack_id.clone(),
    }
    .filter(|owner| !owner.trim().is_empty())
    .unwrap_or_default();
    // A Telegram hub has no Slack DM to find: its lead is the owner's private chat, so lane
    // events and system-turn reports are queued as Telegram rows the connector posts.
    let lead_fallback = if home_platform == "telegram" && !lead_owner.is_empty() {
        launch.hub.owner_session().storage_key()
    } else {
        lead_fallback
    };
    if ferryx_hub::autonomy::action_loop_enabled() {
        let action_pool = launch.hub.pool.clone();
        let (owner, fallback) = (lead_owner.clone(), lead_fallback.clone());
        tasks.push(ferryx_foundation::task::spawn(
            ferryx_hub::running_bot::carry(async move {
                let lead = ferryx_hub::lanes::lead::resolve(&action_pool, &owner, &fallback).await;
                if let Err(error) = ferryx_hub::autonomy::serve(action_pool, lead).await {
                    tracing::warn!(%error, "action loop stopped");
                }
            }),
        ));
    }
    // The kibitzer reviews open items on its own clock and files a wake as a digest topic;
    // evaluate() enforces arming, spacing, the daily cap and quiet hours, so a tick is cheap
    // when nothing is due.
    {
        let pool = launch.hub.pool.clone();
        let (owner, fallback) = (lead_owner.clone(), lead_fallback.clone());
        tasks.push(ferryx_foundation::task::spawn(
            ferryx_hub::running_bot::carry(async move {
                let lead = ferryx_hub::lanes::lead::resolve(&pool, &owner, &fallback).await;
                if let Err(error) = ferryx_hub::lanes::kibitzer::ensure_lead(&pool, &lead).await {
                    tracing::warn!(%error, %lead, "kibitzer lead was not registered");
                }
                loop {
                    // The supervisor core is the only model; there is no fallback.
                    match ferryx_hub::supervisor::core_agent::installed() {
                        Some(core) => {
                            let model = ferryx_hub::supervisor::core_model::CoreModel::new(
                                core,
                                KIBITZER_DEADLINE,
                            );
                            match ferryx_hub::lanes::kibitzer::evaluate(&pool, &lead, &model).await
                            {
                                Ok(true) => tracing::info!(%lead, "kibitzer filed a digest topic"),
                                Ok(false) => {}
                                Err(error) => {
                                    tracing::warn!(%error, %lead, "kibitzer evaluation failed")
                                }
                            }
                        }
                        None => tracing::warn!(
                            %lead,
                            "kibitzer evaluation skipped: the supervisor core is not running"
                        ),
                    }
                    tokio::time::sleep(std::time::Duration::from_secs(5 * 60)).await;
                }
            }),
        ));
    }
    // Lane events run as model turns only on the supervisor core with its work tools, whatever
    // chat platform is configured. Without a core they go to the owner through the report gate as
    // received: no other model answers them, and none is stranded.
    {
        let pool = launch.hub.pool.clone();
        let (owner, fallback) = (lead_owner.clone(), lead_fallback.clone());
        let engine = core_conversation();
        let relay_supervisor = Arc::clone(&supervisor);
        tasks.push(ferryx_foundation::task::spawn(
            ferryx_hub::running_bot::carry(async move {
                let lead = ferryx_hub::lanes::lead::resolve(&pool, &owner, &fallback).await;
                match engine {
                    Some(engine) => {
                        ferryx_hub::supervisor::system_work::serve(pool, engine, lead).await
                    }
                    None => {
                        ferryx_hub::supervisor::system_work::serve_without_engine(
                            pool,
                            relay_supervisor,
                            lead,
                        )
                        .await
                    }
                }
            }),
        ));
    }
    // The project assistant wakes the engine only when a project changed: on every nudge (a lane
    // event, a lane PR write, a changed PR lane, applied goal state) and on its fallback tick.
    // Each tick reads the pause flag and the settings, so `ferryx-cli supervisor assistant`
    // takes effect without a restart. Without a core there is no assistant.
    if let Some(engine) = core_conversation() {
        let pool = launch.hub.pool.clone();
        let fleet: Arc<dyn ferryx_hub::supervisor::session_tools::FleetSource> =
            Arc::new(panel_autonomy::FullFleet {
                state: Arc::clone(launch.server.remote_state()),
            });
        let home = launch.hub.owner_session().storage_key();
        tasks.push(ferryx_foundation::task::spawn(
            ferryx_hub::running_bot::carry(async move {
                let assistant = ferryx_hub::supervisor::assistant::AssistantLoop::new(
                    pool,
                    engine,
                    fleet,
                    Arc::new(supervisor_prs),
                    assistant_owner_home().await,
                    Some(home),
                );
                assistant.serve().await;
            }),
        ));
    }
    // The Slack side of delivery: commitment and report-lesson sweeps and the Slack outbox.
    #[cfg(feature = "hub-slack")]
    if installed.slack_turns.is_some() {
        let pool = launch.hub.pool.clone();
        tasks.push(ferryx_foundation::task::spawn(
            ferryx_hub::running_bot::carry(ferryx_hub::chat::slack_turn::serve_slack_delivery(
                pool,
            )),
        ));
    }
    tasks.push(ferryx_foundation::task::spawn(
        ferryx_hub::running_bot::carry(ferryx_hub::owner_alert::serve_delivery(
            launch.hub.pool.clone(),
            launch.hub.owner_session().storage_key(),
        )),
    ));
    // Owner commands stop terminal workers through this bridge; the watchdog and the sleep hold
    // work without the supervisor's core.
    ferryx_hub::supervisor::owner_commands::install_agent_control(launch.bridge.clone());
    tasks.push(ferryx_foundation::task::spawn(
        ferryx_hub::running_bot::carry(ferryx_hub::supervisor::core_watch::serve(
            launch.hub.pool.clone(),
            launch.hub.owner_session().storage_key(),
        )),
    ));
    tasks.push(ferryx_foundation::task::spawn(
        ferryx_hub::running_bot::carry(super::awake::keep_awake_while_running(
            launch.hub.pool.clone(),
        )),
    ));
    // One owner alert per low crossing of the hub data volume, and one when it has space again.
    tasks.push(ferryx_foundation::task::spawn(
        ferryx_hub::running_bot::carry(ferryx_hub::readiness::serve_disk_watch(
            launch.hub.pool.clone(),
            launch.hub.owner_session().storage_key(),
        )),
    ));
    // The owner's secretary: reminders, watches, scheduled jobs, the morning brief and the away
    // digest, reading the calendars connected with `ferryx-cli calendar connect`.
    {
        let pool = launch.hub.pool.clone();
        let secretary_supervisor = Arc::clone(&supervisor);
        let home = launch.hub.owner_session().storage_key();
        let phraser = ferryx_hub::supervisor::core_agent::installed().map(|core| {
            Arc::new(ferryx_hub::secretary::brief::ModelPhraser(Arc::new(
                ferryx_hub::supervisor::core_model::CoreModel::new(core, BRIEF_DEADLINE),
            ))) as Arc<dyn ferryx_hub::secretary::brief::BriefPhraser>
        });
        let brief_engine = core_conversation();
        tasks.push(ferryx_foundation::task::spawn(ferryx_hub::running_bot::carry(async move {
            // The Projects section of the briefs, written by the project assistant.
            let projects = match brief_engine {
                Some(engine) => {
                    let brief = ferryx_hub::supervisor::assistant::AssistantBrief::new(
                        pool.clone(),
                        engine,
                        assistant_owner_home().await,
                    );
                    Some(Arc::new(brief) as Arc<dyn ferryx_hub::secretary::ProjectBrief>)
                }
                None => None,
            };
            match ferryx_foundation::blocking::run_blocking(|| Ok(crate::cli::calendar::open_registry())).await {
                Ok(Ok(registry)) => ferryx_hub::secretary::install(ferryx_hub::secretary::Deps {
                    calendar: Some(Arc::new(registry)),
                    phraser,
                    projects,
                    ..ferryx_hub::secretary::Deps::default()
                }),
                Ok(Err(error)) => {
                    tracing::warn!(%error, "calendar registry was not opened; the secretary runs without calendars");
                    ferryx_hub::secretary::install(ferryx_hub::secretary::Deps {
                        phraser,
                        projects,
                        ..ferryx_hub::secretary::Deps::default()
                    });
                }
                Err(error) => tracing::warn!(%error, "calendar registry open did not run"),
            }
            ferryx_hub::secretary::runner::serve(pool, secretary_supervisor, Some(home)).await;
        })));
    }
    tasks.push(ferryx_foundation::task::spawn(
        ferryx_hub::running_bot::carry(ferryx_hub::retention::serve(
            launch.hub.pool.clone(),
            super::checkpoint::daemon_hub_dir(),
        )),
    ));
    // T7: hourly supervisor measurement rollup (see docs/supervisor/measurements.md).
    tasks.push(ferryx_foundation::task::spawn(
        ferryx_hub::running_bot::carry(ferryx_hub::supervisor::measurements::serve(
            launch.hub.pool.clone(),
        )),
    ));
    tasks.push(ferryx_foundation::task::spawn(
        ferryx_hub::running_bot::carry(ferryx_hub::inbox_cards::approval::run_age_sweep(
            launch.hub.pool.clone(),
        )),
    ));
    // `/api/agent/sessions` lists and drives panes through the hub's control; the paired hosts
    // it shows are the daemon's fleet watcher's.
    ferryx_hub::sessions::live::install(
        launch.bridge.clone(),
        Arc::new(panel_autonomy::PairedFleet {
            state: Arc::clone(launch.server.remote_state()),
        }),
    );
    // The pull-request lane: refreshed every minute with the owner's gh sign-in, published as
    // `panel.prs` and served by `GET supervisor/prs`. Only the lease holder's generation runs it.
    {
        let state = Arc::clone(launch.server.remote_state());
        tasks.push(ferryx_foundation::task::spawn(
            ferryx_hub::running_bot::carry(ferryx_hub::supervisor::pr_lane::serve(
                launch.hub.pool.clone(),
                move || live_session_branches(Arc::clone(&state)),
                publish_panel_prs,
            )),
        ));
    }
    // T7's lane pull-request projection, and the sweep that settles on it (T6). Both halves are one
    // task on purpose: a merge observed here settles the row in the same pass, in the right order.
    // The `gh` read is `GhPrSource`, which reuses the module's one read-only `pr view` argv on a
    // blocking worker. Aborting this generation's tasks (lease loss, handover, `hub stop`) is what
    // stops it; the loop owns no restart policy of its own.
    tasks.push(ferryx_foundation::task::spawn(
        ferryx_hub::running_bot::carry(ferryx_hub::lane_pr_sync::serve(
            launch.hub.pool.clone(),
            Arc::new(crate::ipc::github_pr::GhPrSource),
            ferryx_hub::lane_pr_sync::SYNC_EVERY,
            publish_panel_lanes,
        )),
    ));
    // The judge records its calls and breakers in the hub store; breakers never message the owner.
    ferryx_hub::judge::install_pool(launch.hub.pool.clone());
    // Caps plain bot posts per owner conversation and posts the collapse line of held ones.
    tasks.push(ferryx_foundation::task::spawn(
        ferryx_hub::running_bot::carry(ferryx_hub::outbound_rate::serve(launch.hub.pool.clone())),
    ));
    // omo's Full Disk Access owner DM, once per hub binary.
    {
        let pool = launch.hub.pool.clone();
        let owner = launch.hub.owner_session().storage_key();
        let marker_bot = bot.clone();
        tasks.push(ferryx_foundation::task::spawn(
            ferryx_hub::running_bot::carry(async move {
                let Ok((denied, identity)) = crate::ipc::run_blocking(|| {
                    let denied = crate::permissions::check_full_disk_access()
                        == crate::permissions::PermissionStatus::Denied;
                    let identity = std::env::current_exe()
                        .and_then(std::fs::metadata)
                        .map(|meta| {
                            let modified = meta
                                .modified()
                                .ok()
                                .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
                                .map_or(0, |since| since.as_secs());
                            format!("{}:{modified}", meta.len())
                        })
                        .unwrap_or_default();
                    Ok((denied, identity))
                })
                .await
                else {
                    return;
                };
                let Some(home) = std::env::var_os("HOME").map(std::path::PathBuf::from) else {
                    return;
                };
                let marker = ferryx_hub::supervisor_home::supervisor_home_in(&home, &marker_bot)
                    .join("fda-dm-marker");
                if let Err(error) = ferryx_hub::owner_alert::alert_missing_full_disk_access(
                    &pool, &owner, denied, &marker, &identity,
                )
                .await
                {
                    tracing::warn!(%error, "full disk access alert failed");
                }
            }),
        ));
    }
    // omo's cron triage and auto-fix: queued cron problems go to the remediator. A job that
    // needs the owner is told in the owner DM; a verified fix is reported in the home channel.
    tasks.push(ferryx_foundation::task::spawn(
        ferryx_hub::running_bot::carry(ferryx_hub::cron_remediate::serve(
            launch.hub.pool.clone(),
            Arc::clone(&supervisor),
            Some(launch.hub.owner_session().storage_key()),
            Some(launch.hub.home_session().storage_key()),
        )),
    ));
    for task in &tasks {
        HUB_TASKS.track(task);
    }
    Generation {
        tasks,
        mhc_supervisor,
        supervisor,
        installed,
    }
}

/// The owner home the project assistant checks the supervisor's enablement against, as the
/// supervisor switch stamps it ([`ferryx_hub::supervisor::settings::current_owner_home`]); it
/// reads the hub env file, so off the async runtime threads.
async fn assistant_owner_home() -> Option<String> {
    match ferryx_hub::running_bot::spawn_blocking(ferryx_foundation::task::boxed_job(
        ferryx_hub::supervisor::settings::current_owner_home,
    ))
    .await
    {
        Ok(home) => home,
        Err(error) => {
            tracing::warn!(%error, "the owner home was not read; the project assistant stays off");
            None
        }
    }
}

pub(super) async fn post_cron_delivery(item: &ferryx_hub::schedule::DueDelivery) -> Option<String> {
    let mut errors = Vec::new();
    for target in &item.targets {
        let platform = match target.platform.as_str() {
            "slack" => Some(ferryx_hub::chat_gate::SLACK),
            "discord" => Some(ferryx_hub::chat_gate::DISCORD),
            "telegram" => Some(ferryx_hub::chat_gate::TELEGRAM),
            _ => None,
        };
        if let Some(platform) = platform {
            // A token nobody answered about yet is waited for, not reported as unconfigured.
            if let Some(reason) = chat_tokens::settle(platform).await {
                errors.push(reason);
                continue;
            }
        }
        let posted = match target.platform.as_str() {
            "slack" => {
                post_slack_delivery(&target.chat_id, target.thread_id.as_deref(), &item.text).await
            }
            "discord" => post_discord_delivery(&target.chat_id, &item.text).await,
            "telegram" => post_telegram_delivery(&target.chat_id, &item.text).await,
            other => Err(ferryx_hub::HubError::message(format!(
                "unconfigured delivery transport: {other}"
            ))),
        };
        match posted {
            Ok(true) => {}
            Ok(false) => errors.push(format!(
                "unconfigured delivery transport: {}",
                target.platform
            )),
            Err(error) => errors.push(error.to_string()),
        }
    }
    if errors.is_empty() {
        if let Some(ack) = &item.ack {
            if let Err(error) = ferryx_hub::schedule::run_ack(ack).await {
                return Some(error.to_string());
            }
        }
        None
    } else {
        Some(errors.join("; "))
    }
}

pub(super) async fn post_slack_delivery(
    channel: &str,
    thread: Option<&str>,
    text: &str,
) -> ferryx_hub::Result<bool> {
    #[cfg(feature = "hub-slack")]
    {
        return ferryx_hub::chat::slack::deliver(channel, thread, text).await;
    }
    #[cfg(not(feature = "hub-slack"))]
    {
        let _ = (channel, thread, text);
        Ok(false)
    }
}

pub(super) async fn post_discord_delivery(channel: &str, text: &str) -> ferryx_hub::Result<bool> {
    #[cfg(feature = "hub-discord")]
    {
        return ferryx_hub::chat::discord::deliver(channel, text).await;
    }
    #[cfg(not(feature = "hub-discord"))]
    {
        let _ = (channel, text);
        Ok(false)
    }
}

pub(super) async fn post_telegram_delivery(chat_id: &str, text: &str) -> ferryx_hub::Result<bool> {
    #[cfg(feature = "hub-telegram")]
    {
        return ferryx_hub::chat::telegram::deliver(chat_id, text).await;
    }
    #[cfg(not(feature = "hub-telegram"))]
    {
        let _ = (chat_id, text);
        Ok(false)
    }
}

pub(super) fn home_dir() -> std::path::PathBuf {
    ferryx_hub::hub_env::home().unwrap_or_else(|| std::path::PathBuf::from("."))
}

/// The supervisor core as the hub's own conversations use it, when it started.
fn core_conversation() -> Option<Arc<dyn ferryx_hub::chat::owner_turn::Conversation>> {
    ferryx_hub::supervisor::core_agent::installed()
        .map(|core| core as Arc<dyn ferryx_hub::chat::owner_turn::Conversation>)
}
