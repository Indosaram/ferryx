use super::*;

/// The holder's Slack wait after a takeover, zero without a lease client.
pub fn takeover_wait() -> std::time::Duration {
    lease_gate().map_or(std::time::Duration::ZERO, |lease| lease.takeover_wait())
}

/// Spawns `future` once the previous holder's lease deadline (+5s) has passed on this
/// machine's monotonic clock, so a messenger's connection (and what runs beside it) of a new
/// holder never overlaps the old holder's. The wait is read from the lease now, at spawn.
pub fn spawn_after_takeover<F>(future: F) -> tokio::task::JoinHandle<F::Output>
where
    F: std::future::Future + Send + 'static,
    F::Output: Send + 'static,
{
    ferryx_foundation::task::spawn(ferryx_hub::running_bot::carry(
        ferryx_hub::holder::after_takeover(takeover_wait(), future),
    ))
}

/// The supervisor runtime a request served outside the generation's tasks writes through: the
/// running generation's, so its writes wake that generation's dispatcher and scheduler and
/// reach its views. With no generation running, one nothing listens to: the write is durable
/// and the next generation's start-up scan and rescans read it.
pub fn generation_runtime() -> Arc<ferryx_hub::supervisor::SupervisorRuntime> {
    slot_get(&SUPERVISOR_RUNTIME).unwrap_or_else(ferryx_hub::supervisor::SupervisorRuntime::current)
}

/// What every messenger of the adapter table connects with.
pub fn listen_context(launch: &HubLaunch) -> ferryx_hub::chat::adapter::ListenContext {
    let control: Arc<dyn ferryx_hub::agent_control::AgentControl> = launch.bridge.clone();
    ferryx_hub::chat::adapter::ListenContext {
        pool: launch.hub.pool.clone(),
        control,
        config: launch.config.clone(),
        #[cfg(any(feature = "hub-slack", feature = "hub-discord"))]
        profiles: launch.profiles.clone(),
        #[cfg(not(any(feature = "hub-slack", feature = "hub-discord")))]
        profiles: Default::default(),
        #[cfg(any(feature = "hub-slack", feature = "hub-discord"))]
        meta_session_id: launch.meta_session_id.clone(),
        #[cfg(not(any(feature = "hub-slack", feature = "hub-discord")))]
        meta_session_id: String::new(),
    }
}

const KIBITZER_DEADLINE: std::time::Duration = std::time::Duration::from_secs(5 * 60);
const BRIEF_DEADLINE: std::time::Duration = std::time::Duration::from_secs(2 * 60);

impl Generation {
    /// The first step of handing the supervisor on (`supervisor_move`): no message is taken or
    /// handed to a pane any more. The route and every other task of the generation stop, and the
    /// route and launcher are withdrawn, while the panes and their credentials still exist, so a
    /// message is never typed into a pane that is about to stop. [`Self::end`] follows.
    pub async fn stop_intake(&mut self) {
        self.supervisor.cancel_generation();
        ferryx_hub::supervisor::command_guard::end_owner_waits();
        for task in &self.tasks {
            task.abort();
        }
        for task in self.tasks.drain(..) {
            if let Err(error) = task.await {
                if !error.is_cancelled() {
                    tracing::error!(%error, "a supervisor task failed while the supervisor was handed on");
                }
            }
        }
        if let Some(mine) = &self.installed.messages {
            if ferryx_hub::supervisor::messages::installed()
                .is_some_and(|current| Arc::ptr_eq(&current, mine))
            {
                ferryx_hub::supervisor::messages::install(None);
            }
        }
        if let Some(mine) = &self.installed.launcher {
            if ferryx_hub::supervisor::pane_host::installed()
                .is_some_and(|current| Arc::ptr_eq(&current, mine))
            {
                ferryx_hub::supervisor::pane_host::install(None);
            }
        }
    }

    /// Aborts the generation's tasks and waits for them to end, so a following start
    /// reconciles only after the predecessor dispatcher stopped. On every platform: a setup
    /// restart, a lease stand-down and `hub stop` end the generation before the next starts.
    /// Once its tasks ended, what it installed for the process goes with it: the paired-lane
    /// transport, the dispatcher's fence gate, what its messengers installed and its supervisor
    /// runtime as the requests' one.
    pub async fn end(self) {
        self.supervisor.cancel_generation();
        // A command waiting for the owner is refused now, not after its wait ran out.
        ferryx_hub::supervisor::command_guard::end_owner_waits();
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
        // Dropping them withdraws what the messengers' connections installed.
        drop(self.installed.connections);
        if slot_get(&SUPERVISOR_RUNTIME).is_some_and(|current| current.id() == self.supervisor.id())
        {
            slot_set(&SUPERVISOR_RUNTIME, None);
        }
        ferryx_hub::supervisor::SupervisorRuntime::clear_current(self.supervisor.id());
        // The route and launcher go before the credentials: nothing hands a message over to a
        // pane whose tools already ended.
        if let Some(mine) = &self.installed.messages {
            if ferryx_hub::supervisor::messages::installed()
                .is_some_and(|current| Arc::ptr_eq(&current, mine))
            {
                ferryx_hub::supervisor::messages::install(None);
            }
        }
        if let Some(mine) = &self.installed.launcher {
            if ferryx_hub::supervisor::pane_host::installed()
                .is_some_and(|current| Arc::ptr_eq(&current, mine))
            {
                ferryx_hub::supervisor::pane_host::install(None);
            }
        }
        // No pane session credential or turn outlives the generation that issued it.
        ferryx_hub::supervisor::pane_tools::end_generation(self.supervisor.id()).await;
        ferryx_hub::supervisor::core_agent::stop(self.supervisor.id());
    }
}

/// The supervisor's pane sessions of this generation: the daemon bridge as the pane host, the
/// one launcher every role launches through, the sessions and the message route. Installs the
/// launcher and the route for the process, takes over the guards of the panes a previous hub
/// started and settles what it left open; the caller runs the route as a generation task.
async fn start_pane_sessions(
    launch: &HubLaunch,
    supervisor: &Arc<ferryx_hub::supervisor::SupervisorRuntime>,
    tools: Arc<ferryx_hub::supervisor::pane_tools::PaneTools>,
    data_dir: &std::path::Path,
) -> (
    Arc<ferryx_hub::supervisor::pane_host::PaneLauncher>,
    Arc<ferryx_hub::supervisor::messages::Messages>,
) {
    use ferryx_hub::supervisor::{messages, pane_host, pane_session};
    let pool = launch.hub.pool.clone();
    let host: Arc<dyn pane_host::PaneHost> = launch.bridge.clone();
    let launcher = Arc::new(
        pane_host::PaneLauncher::new(
            host,
            pane_host::GuardContext {
                pool: pool.clone(),
                state_dir: data_dir.join("command-guard"),
                search_path: std::env::var_os("PATH").unwrap_or_default(),
            },
        )
        .with_owner_memory(ferryx_hub::supervisor::memory_name_for(
            &hosted_bot_or_default(),
        )),
    );
    pane_host::install(Some(Arc::clone(&launcher)));
    let sessions = Arc::new(pane_session::PaneSessions::new(
        pool.clone(),
        Arc::clone(supervisor),
        Arc::clone(&launcher),
        tools,
        data_dir.to_path_buf(),
        launch.hub.owner_session().storage_key(),
    ));
    let fleet: Arc<dyn ferryx_hub::supervisor::session_tools::FleetSource> =
        Arc::new(panel_autonomy::FullFleet {
            state: Arc::clone(launch.server.remote_state()),
        });
    // Channel and person sessions work in a private folder, never the home folder (decision 7).
    let channel_folder = pane_host::channel_folder(&data_dir.join("command-guard"));
    if let Err(error) = tokio::fs::create_dir_all(&channel_folder).await {
        tracing::warn!(%error, "the channel sessions' private folder was not made; their panes fail to start until it is");
    }
    let defaults = messages::SessionDefaults {
        cwd: channel_folder.to_string_lossy().into_owned(),
        choice: pane_session::SessionChoice::agent(pane_session::DEFAULT_AGENT),
    };
    // What the earlier supervisor left over is carried before the route takes any message; until
    // it is, the route is not installed and the next hub start tries again.
    let carried =
        ferryx_hub::supervisor::carry_over::run(&pool, launcher.host().as_ref(), &defaults).await;
    let route = Arc::new(messages::Messages::new(
        pool,
        sessions,
        Some(fleet),
        defaults,
    ));
    match carried {
        Ok(Some(report)) => tracing::info!(
            carried = report.carried.len(),
            left = report.left.len(),
            backup = ?report.backup,
            "what the earlier supervisor left over was carried into the pane sessions"
        ),
        Ok(None) => {}
        Err(error) => {
            tracing::error!(code = %error.code, message = %error.message, "what the earlier supervisor left over was not carried; the supervisor takes no message until a hub start carries it");
            return (launcher, route);
        }
    }
    if let Err(error) = route.reconcile().await {
        tracing::error!(%error, "the supervisor messages a previous hub left open were not reconciled; the route retries them as it runs");
    }
    // Renew guards (restarting only panes whose guard could not be taken over) AFTER reconciling
    // turns completed under the previous hub, and before resuming missing role panes or opening intake.
    guard_role_panes(route.sessions()).await;
    // Decision L: the panes the previous hub left are resumed before the route takes messages.
    supervisor_move::resume_role_panes(Arc::clone(route.sessions())).await;
    // A message that waited here while its files were staged on another computer never runs without them.
    supervisor_pane_files::fail_left_behind(&route).await;
    messages::install(Some(Arc::clone(&route)));
    (launcher, route)
}

/// Takes over the guards of the role panes a previous hub left running (E2E-9). The control
/// socket is served and listening first: a guard is renewed, and a restarted pane armed, only
/// through it. A pane whose guard is still not renewed is never left running: it is restarted
/// under a new guard, and closed when that fails.
pub async fn guard_role_panes(sessions: &Arc<ferryx_hub::supervisor::pane_session::PaneSessions>) {
    use ferryx_hub::supervisor::pane_session::Demand;
    if !control_ready(CONTROL_BIND_BOUND).await {
        tracing::warn!("the hub control socket is not listening yet; the panes whose guard cannot be renewed are restarted or closed");
    }
    let unguarded = match sessions.adopt_guards().await {
        Ok(unguarded) => unguarded,
        Err(error) => {
            tracing::warn!(%error, "the supervisor panes' guards were not taken over; every pane is restarted");
            match sessions.list().await {
                Ok(rows) => rows
                    .into_iter()
                    .filter(|row| row.pane.is_some())
                    .map(|row| row.session)
                    .collect(),
                Err(error) => {
                    tracing::error!(%error, "the supervisor pane sessions were not read; their panes are not checked");
                    return;
                }
            }
        }
    };
    if unguarded.is_empty() {
        return;
    }
    let panes: std::collections::HashMap<String, String> = match sessions.list().await {
        Ok(rows) => rows
            .into_iter()
            .filter_map(|row| row.pane.map(|pane| (row.session, pane)))
            .collect(),
        Err(_) => std::collections::HashMap::new(),
    };
    for session in unguarded {
        let restarted = sessions
            .ensure(
                &session,
                Demand {
                    idle: true,
                    fresh_process: true,
                    start: false,
                    stop: false,
                },
            )
            .await;
        match restarted {
            Ok(live) => {
                tracing::info!(%session, pane = %live.pane, "a supervisor pane whose guard was not renewed runs again under a new guard")
            }
            Err(error) => {
                tracing::warn!(%session, %error, "a supervisor pane whose guard was not renewed did not restart; it is closed");
                if let Some(pane) = panes.get(&session) {
                    if let Err(error) = sessions.launcher().close(pane).await {
                        tracing::error!(%session, %error, "a supervisor pane without a renewed guard was not closed");
                    }
                }
            }
        }
    }
}

/// The supervisor's dispatcher for this hub generation. It drains committed ready intents at
/// start (the startup drain), then on every in-process admission wake and on a bounded rescan
/// that picks up admissions committed by `ferryx-cli mcp`. Only this daemon transmits: the
/// MCP process has no observer and only admits. `idle` is the observer loop's ledger of idle
/// readings, read after each committed start.
pub fn spawn_supervisor_dispatcher(
    launch: &HubLaunch,
    supervisor: &Arc<ferryx_hub::supervisor::SupervisorRuntime>,
    idle: Arc<ferryx_hub::supervisor::receipts::IdleLedger>,
    mut converted: tokio::sync::watch::Receiver<bool>,
) -> tokio::task::JoinHandle<()> {
    // Each generation is one holder term: its fence reaches every daemon before a dispatch.
    let fence_gate = crate::agent_control::fence::dispatcher_fence_gate(
        launch.bridge.client.clone(),
        launch.bridge.gateway.clone(),
    );
    slot_set(&FENCE_GATE, Some(Arc::clone(&fence_gate)));
    // Local work runs in worker panes on the agents the pane host lists; with none usable the goal
    // waits with the reason.
    let queue = ferryx_hub::supervisor::run_queue::RunQueue::new(
        launch.hub.pool.clone(),
        Arc::clone(supervisor),
    );
    ferryx_hub::supervisor::owner_commands::install_run_queue(queue.clone());
    let dispatcher = ferryx_hub::supervisor::dispatcher::Dispatcher::new(
        launch.hub.pool.clone(),
        Arc::clone(supervisor),
        launch.bridge.clone(),
        queue,
        ferryx_hub::agent_control::LOCAL_HOST_ID,
    )
    .with_idle_ledger(idle)
    .with_fence_gate(fence_gate)
    .with_resource_probe(Arc::new(lane_launch::DaemonResourceProbe));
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
pub fn spawn_supervisor_wakes(
    launch: &HubLaunch,
    supervisor: &Arc<ferryx_hub::supervisor::SupervisorRuntime>,
    judge_pool: ferryx_hub::goals::SqlitePool,
) -> tokio::task::JoinHandle<()> {
    let pool = launch.hub.pool.clone();
    // Settled runs are verified from their durable receipts: the deterministic state moves,
    // then fresh checks and the supervisor's verdict on them.
    // Without a pool the configured supervisor budget is not enforced and no judge_calls rows
    // are written.
    let judge = std::sync::Arc::new(
        ferryx_hub::judge::Judge::from_config(ferryx_hub::judge::typesafe_from_env())
            .with_pool(judge_pool),
    );
    let driver = ferryx_hub::supervisor::completion::CompletionDriver::new(
        pool.clone(),
        Arc::clone(supervisor),
        judge,
        launch.bridge.clone(),
        ferryx_hub::agent_control::LOCAL_HOST_ID,
    )
    .with_workers(ferryx_hub::supervisor::run_queue::Workers::default());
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

/// The supervisor's watchdog for this hub generation: enforces block limits, objection windows,
/// phase deadlines, spaced retries, and periodic work-rule checks.
pub fn spawn_supervisor_watchdog(
    launch: &HubLaunch,
    supervisor: &Arc<ferryx_hub::supervisor::SupervisorRuntime>,
    mut converted: tokio::sync::watch::Receiver<bool>,
) -> tokio::task::JoinHandle<()> {
    let pool = launch.hub.pool.clone();
    let supervisor = Arc::clone(supervisor);
    let stopper: Arc<dyn ferryx_hub::lanes::settle_stop::SessionStopper> = Arc::new(
        ferryx_hub::lanes::settle_stop::AgentControlStopper(launch.bridge.clone()),
    );
    ferryx_foundation::task::spawn(ferryx_hub::running_bot::carry(async move {
        let _ = converted.wait_for(|done| *done).await;
        ferryx_hub::supervisor::watchdog::run(pool, supervisor, Some(stopper)).await;
    }))
}

/// The supervisor's notice relay for this hub generation: delivers committed `work_outbox`
/// notices through the report gate and marks acceptance transactionally.
pub fn spawn_supervisor_notice_relay(
    launch: &HubLaunch,
    supervisor: &Arc<ferryx_hub::supervisor::SupervisorRuntime>,
    mut converted: tokio::sync::watch::Receiver<bool>,
) -> tokio::task::JoinHandle<()> {
    let pool = launch.hub.pool.clone();
    let supervisor = Arc::clone(supervisor);
    ferryx_foundation::task::spawn(ferryx_hub::running_bot::carry(async move {
        let _ = converted.wait_for(|done| *done).await;
        ferryx_hub::supervisor::notice_relay::run(pool, supervisor).await;
    }))
}

/// Re-arms the owner answer obligations a stop left open: every `owner_answer_obligations` row
/// still unanswered and inside its reminder window gets its holding-line timer again, with a
/// notifier for its own adapter, so an owner whose answer was cut off by a restart is told the
/// hub is still on it instead of being silently dropped. A request whose turn was cut off or
/// failed also runs again (`obligations::resume_forever`). Runs as this generation's task, so a
/// stand-down ends the timers with the generation.
pub fn spawn_supervisor_obligation_recovery(launch: &HubLaunch) -> tokio::task::JoinHandle<()> {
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
pub async fn rearm_owner_obligations(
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
pub fn spawn_supervisor_recovery(_launch: &HubLaunch) -> tokio::task::JoinHandle<()> {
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
pub fn spawn_lane_oversight(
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

/// Forwards the generation's change announcements ([`ferryx_hub::supervisor::changes`]) to the
/// desktop and phone Supervisor views as `supervisor_changed {goalId}`, so a goal the dispatcher,
/// a worker receipt or the wake scheduler moved is refetched without an owner action, and as
/// `{supervisorConverse}` for an app request the hub answered by running it again. A lagged
/// forwarder sends one `{lagged: true}` change: the views refetch everything. The owner's "stop"
/// and "resume" go out as `{ownerStop: true}`, on which a standby follows them.
pub fn spawn_supervisor_change_forwarder(
    launch: &HubLaunch,
    supervisor: &ferryx_hub::supervisor::SupervisorRuntime,
) -> tokio::task::JoinHandle<()> {
    use ferryx_hub::supervisor::changes::Change;
    use tokio::sync::broadcast::error::RecvError;
    let state = Arc::clone(launch.server.remote_state());
    let mut changes = supervisor.changes().subscribe();
    let mut stops = ferryx_hub::supervisor::owner_commands::stop_changes();
    ferryx_foundation::task::spawn(ferryx_hub::running_bot::carry(async move {
        loop {
            let payload = tokio::select! {
                change = changes.recv() => match change {
                    Ok(Change::Goal(goal_id)) => json!({ "goalId": goal_id }),
                    Ok(Change::Converse(request_id)) => json!({ "supervisorConverse": request_id }),
                    Err(RecvError::Lagged(_)) => json!({ "lagged": true }),
                    Err(RecvError::Closed) => break,
                },
                _ = stops.changed() => json!({ (super::holder_events::OWNER_STOP_CHANGED): true }),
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
/// so loopback `POST /api/cron/runs/{run_id}/deliver` routes through [`post_cron_targets`],
/// which never acknowledges (so `schedule::run_one_claimed` runs `ack_command` once).
struct DaemonCronDeliverer;

#[async_trait]
impl ferryx_hub::http::CronDeliverer for DaemonCronDeliverer {
    async fn deliver(
        &self,
        item: ferryx_hub::schedule::DueDelivery,
    ) -> Vec<ferryx_hub::schedule::MissedTarget> {
        post_cron_targets(&item).await
    }
}

/// `supervisor` is this generation's supervisor state, created by the caller right before the
/// call: every task below acts in it, its bridge fences and re-checks sends with it, and it ends
/// with them (`Generation::end`).
pub async fn spawn_generation(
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
    // Before anything here can post: every message put in a messenger is recorded.
    ferryx_hub::chat::posts::install_pool(launch.hub.pool.clone());
    let mut tasks = Vec::new();
    #[cfg(feature = "hub-discord")]
    ferryx_hub::voice_session::install(launch.hub.pool.clone());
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
    // The core for one-line judgments, which run the installed harness's one-shot mode with
    // every tool off; conversations, delegated work, reviews and jobs run in panes. A hub that
    // cannot start it still runs, and the core watchdog tells the owner.
    let data_dir = ferryx_hub::supervisor_home::supervisor_home_in(&home_dir(), &bot);
    if let Err(error) = ferryx_hub::supervisor::core_agent::start(
        &launch.hub.pool,
        &data_dir,
        Arc::clone(&supervisor),
    )
    .await
    {
        tracing::error!(%error, "the supervisor core did not start");
    }
    tasks.push(spawn_supervisor_dispatcher(
        launch,
        &supervisor,
        idle,
        converted.clone(),
    ));
    let mut installed = Installed {
        paired: ferryx_hub::paired_lane::installed_host(),
        fence_gate: slot_get(&FENCE_GATE),
        ..Installed::default()
    };
    tasks.push(spawn_supervisor_change_forwarder(launch, &supervisor));
    tasks.push(super::spawn_goal_report_push(
        launch.server.remote_state(),
        &supervisor,
    ));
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
    // The models the owner's mhc resolves to are recorded for the hub dashboard.
    tasks.push(ferryx_foundation::task::spawn(
        ferryx_hub::running_bot::carry(setup::record_mhc_models(launch.hub.pool.clone())),
    ));
    // An installation set up before the hub knew its Slack owner moves its local owner identity
    // to the Slack owner, so the owner's Slack messages reach the supervisor after an upgrade.
    tasks.push(ferryx_foundation::task::spawn(
        ferryx_hub::running_bot::carry(setup::rekey_owner_on_start(
            launch.hub.pool.clone(),
            launch.config.owner_on(ferryx_hub::chat::slack::PLATFORM),
        )),
    ));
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
    let mut supervisor_chat_tools = ferryx_hub::supervisor::app_work::SupervisorChatWorkTools::new(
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
    #[cfg(any(
        feature = "hub-telegram",
        feature = "hub-discord",
        feature = "hub-slack"
    ))]
    {
        let mut chats = ferryx_hub::chat::work_tools::ChatWorkTools::new(
            launch.hub.pool.clone(),
            Arc::clone(&supervisor),
        );
        if let Some(sessions) = &sessions {
            chats = chats.with_sessions(sessions.clone());
        }
        router.register(WorkScopeKind::Chat, std::sync::Arc::new(chats));
    }
    // A long-lived pane session's turn acts with the rights of the person whose message it
    // answers, checked at each call.
    let mut pane_work = ferryx_hub::supervisor::pane_tools::PaneWorkTools::new(
        launch.hub.pool.clone(),
        Arc::clone(&supervisor),
    );
    if let Some(sessions) = &sessions {
        pane_work = pane_work.with_sessions(sessions.clone());
    }
    router.register(WorkScopeKind::PaneSession, std::sync::Arc::new(pane_work));
    // Every core turn's tools call this one router.
    ferryx_hub::supervisor::core_tools::install(std::sync::Arc::new(router));
    let pane_tools = ferryx_hub::supervisor::pane_tools::PaneTools::new(
        launch.hub.pool.clone(),
        Arc::clone(&supervisor),
        ferryx_hub::supervisor::core_tools::hub(),
        data_dir.join("secrets").join("core-tools").join("sessions"),
    )
    .with_admission(Arc::new(ferryx_hub::chat::intake::admits_principal));
    match ferryx_hub::supervisor::pane_tools::install(pane_tools).await {
        Ok((tools, _reconciled)) => {
            let (launcher, messages) =
                start_pane_sessions(launch, &supervisor, tools, &data_dir).await;
            tasks.push(ferryx_foundation::task::spawn(
                ferryx_hub::running_bot::carry(Arc::clone(&messages).run()),
            ));
            installed.launcher = Some(launcher);
            installed.messages = Some(messages);
        }
        Err(failure) => {
            tracing::error!(code = %failure.code, message = %failure.message, "the pane session tools did not start; the supervisor's pane sessions do not run");
        }
    }
    // After the pane sessions: a goal waiting for its verdict asks through their message route,
    // and one that finds no route is held for the owner.
    tasks.push(spawn_supervisor_wakes(
        launch,
        &supervisor,
        launch.hub.pool.clone(),
    ));
    tasks.push(spawn_supervisor_watchdog(
        launch,
        &supervisor,
        converted.clone(),
    ));
    tasks.push(spawn_supervisor_notice_relay(
        launch,
        &supervisor,
        converted,
    ));
    // Owner memory seeding runs as this generation's task: only on
    // the lease holder, and a stand-down ends it with the generation.
    tasks.push(ferryx_foundation::task::spawn(
        ferryx_hub::running_bot::carry(setup::auto_setup(
            launch.hub.pool.clone(),
            Arc::clone(launch.server.remote_state()),
            home_dir(),
        )),
    ));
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
    // (`cron::start_cron`). Every configured messenger connects, one connection per generation
    // and only after the previous holder's lease deadline.
    let context = listen_context(launch);
    for adapter in ferryx_hub::chat::adapter::available() {
        if let Some(listener) = adapter.connect(&context).await {
            installed.connections.extend(listener.installed);
            tasks.extend(listener.beside.into_iter().map(spawn_after_takeover));
            tasks.push(spawn_after_takeover(async move {
                ferryx_hub::chat_gate::gate()
                    .supervise(listener.tokens, listener.run)
                    .await;
            }));
        }
    }
    if ferryx_hub::inbox_watch::inbox_enabled() {
        // The inbox reads mail from this daemon's mail backend.
        #[cfg(feature = "mail")]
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
    let lead_owner = ferryx_hub::chat::adapter::adapter_for(home_platform)
        .and_then(|adapter| adapter.configured_owner(&launch.config))
        .filter(|owner| !owner.trim().is_empty())
        .unwrap_or_default()
        .to_owned();
    // Where the owner's private chat is the lead there is no DM to look up: lane events and
    // system-turn reports are queued there for the connector to post.
    let owner_chat_leads = ferryx_hub::chat::adapter::adapter_for(home_platform)
        .is_some_and(|adapter| adapter.leads_with_owner_chat());
    let lead_fallback = if owner_chat_leads && !lead_owner.is_empty() {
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
    // Lane events go to the supervisor's pane session through the message route, whatever chat
    // platform is configured. Without the route they go to the owner through the report gate as
    // received: no turn runs outside a pane, and none is stranded.
    {
        let pool = launch.hub.pool.clone();
        let (owner, fallback) = (lead_owner.clone(), lead_fallback.clone());
        // The route is installed before this loop starts; without it nothing runs a turn.
        let route = installed.messages.clone();
        let relay_supervisor = Arc::clone(&supervisor);
        tasks.push(ferryx_foundation::task::spawn(
            ferryx_hub::running_bot::carry(async move {
                let lead = ferryx_hub::lanes::lead::resolve(&pool, &owner, &fallback).await;
                match route {
                    Some(route) => {
                        ferryx_hub::supervisor::system_work::serve(
                            pool,
                            relay_supervisor,
                            route,
                            lead,
                        )
                        .await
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
    // takes effect without a restart. Without the message route there is no assistant: no
    // project wake runs outside a pane.
    if let Some(route) = installed.messages.clone() {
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
                    route,
                    fleet,
                    Arc::new(supervisor_prs),
                    assistant_owner_home().await,
                    Some(home),
                );
                assistant.serve().await;
            }),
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
        let brief_route = installed.messages.clone();
        tasks.push(ferryx_foundation::task::spawn(ferryx_hub::running_bot::carry(async move {
            // The Projects section of the briefs, written by the project assistant.
            let projects = match brief_route {
                Some(route) => {
                    let brief = ferryx_hub::supervisor::assistant::AssistantBrief::new(
                        pool.clone(),
                        route,
                        assistant_owner_home().await,
                    );
                    Some(Arc::new(brief) as Arc<dyn ferryx_hub::secretary::ProjectBrief>)
                }
                None => None,
            };
            #[cfg(feature = "calendar")]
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
            #[cfg(not(feature = "calendar"))]
            ferryx_hub::secretary::install(ferryx_hub::secretary::Deps {
                phraser,
                projects,
                ..ferryx_hub::secretary::Deps::default()
            });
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

pub async fn post_cron_delivery(item: &ferryx_hub::schedule::DueDelivery) -> Option<String> {
    let missed = post_cron_targets(item).await;
    if !missed.is_empty() {
        let errors: Vec<String> = missed.into_iter().map(|miss| miss.error).collect();
        return Some(errors.join("; "));
    }
    let ack = item.ack.as_ref()?;
    let ran = ferryx_hub::schedule::run_ack(ack).await;
    ran.err().map(|error| error.to_string())
}

/// Posts `item` to every target and returns the ones it missed.
async fn post_cron_targets(
    item: &ferryx_hub::schedule::DueDelivery,
) -> Vec<ferryx_hub::schedule::MissedTarget> {
    use ferryx_hub::schedule::MissedTarget;
    let mut missed = Vec::new();
    for target in &item.targets {
        let Some(adapter) = ferryx_hub::chat::adapter::adapter_for(&target.platform) else {
            missed.extend(MissedTarget::of(target, Ok(false)));
            continue;
        };
        // A token nobody answered about yet is waited for, not reported as unconfigured.
        let posted = match chat_tokens::settle(adapter.id()).await {
            Some(reason) => Err(ferryx_hub::HubError::Unsent(reason)),
            None => {
                adapter
                    .deliver(&target.chat_id, target.thread_id.as_deref(), &item.text)
                    .await
            }
        };
        missed.extend(MissedTarget::of(target, posted));
    }
    missed
}

pub fn home_dir() -> std::path::PathBuf {
    ferryx_hub::hub_env::home().unwrap_or_else(|| std::path::PathBuf::from("."))
}
