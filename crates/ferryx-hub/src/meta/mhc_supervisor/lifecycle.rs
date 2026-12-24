use super::*;

impl Engine {
    pub(super) fn handles(&self) -> MutexGuard<'_, HashMap<String, OpenSession>> {
        self.handles.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The live handle of a role, unless the engine closed it (for any reason).
    pub(super) fn live_handle(&self, key: &str) -> Option<OpenSession> {
        let mut handles = self.handles();
        let open = handles.get(key)?.clone();
        if let Some(reason) = self.client.closed_reason(&open.handle) {
            tracing::info!(role = key, reason = %redact(&reason), "the engine closed a supervisor session; it resumes on next use");
            handles.remove(key);
            self.client.forget_closed(&open.handle);
            return None;
        }
        Some(open)
    }

    pub(super) fn forget(&self, key: &str) {
        self.handles().remove(key);
    }

    /// Closes stdin so the engine's stdio host ends on its own, waits up to `grace` for the
    /// owned process to exit (or, with no owned process, for its stdout to close), then kills
    /// and reaps whatever is left (bounded by [`KILL_WAIT`]). The profile lock is released only
    /// after that. Calling it again is harmless.
    pub(super) async fn terminate(&self, grace: Duration) {
        self.client.close();
        if tokio::time::timeout(grace, self.ended()).await.is_err() {
            tracing::warn!(generation = self.generation, pid = ?self.pid, "mhc supervisor engine did not exit after stdin closed; it is killed");
            self.kill();
            if tokio::time::timeout(KILL_WAIT, self.ended()).await.is_err() {
                tracing::error!(generation = self.generation, pid = ?self.pid, "mhc supervisor engine was not reaped after the kill; its profile lock is released anyway");
            }
        }
        drop(
            self.lock
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take(),
        );
    }

    /// Resolves once the owned process was reaped, or with none, once its stdout closed.
    pub(super) async fn ended(&self) {
        if self.owned {
            let mut exited = self.exited.clone();
            let _ = exited.wait_for(|done| *done).await;
        } else {
            self.client.closed().await;
        }
    }

    pub(super) fn kill(&self) {
        let kill = self
            .kill
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(kill) = kill {
            let _ = kill.send(());
        }
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        // The last handle went without a terminate: kill the owned process, and keep the
        // profile lock until it is reaped so no successor launches beside it.
        let kill = self
            .kill
            .get_mut()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(kill) = kill {
            let _ = kill.send(());
        }
        let lock = self
            .lock
            .get_mut()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let (true, Some(lock)) = (self.owned, lock) {
            let mut exited = self.exited.clone();
            if let Ok(runtime) = tokio::runtime::Handle::try_current() {
                runtime.spawn(crate::running_bot::carry(async move {
                    let _ = tokio::time::timeout(KILL_WAIT, exited.wait_for(|done| *done)).await;
                    drop(lock);
                }));
            }
        }
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        // Runs before the permit is released, so the next holder finds the slot free.
        if let Lease::Slot { slot, inner, .. } = self {
            inner.free_slots().push(*slot);
        }
    }
}

async fn handshake(
    client: &StdioClient,
    profile: &MhcProfile,
) -> Result<ProtocolInfo, SupervisorFault> {
    let timeout = profile.config.timeouts.request;
    let data = client
        .request(json!({"type": "get_protocol_info"}), timeout)
        .await
        .map_err(|error| request_fault("get_protocol_info", error))?;
    let info = parse_protocol_info(&data)?;
    let missing = profile.missing_capabilities(&info.capabilities);
    if !missing.is_empty() {
        return Err(SupervisorFault::Capability { missing });
    }
    client
        .request(
            json!({"type": "set_client_info", "width": 120, "capabilities": CLIENT_CAPABILITIES}),
            timeout,
        )
        .await
        .map_err(|error| request_fault("set_client_info", error))?;
    Ok(info)
}

/// Answers work requests, at most [`MAX_WORK_IN_FLIGHT`] at once; the rest wait in the bounded
/// work queue.
async fn serve_work(inner: Weak<Inner>, engine: Weak<Engine>, mut requests: mpsc::Receiver<Value>) {
    let limit = Arc::new(Semaphore::new(MAX_WORK_IN_FLIGHT));
    while let Some(record) = requests.recv().await {
        let Ok(permit) = limit.clone().acquire_owned().await else {
            return;
        };
        let (Some(inner), Some(engine)) = (inner.upgrade(), engine.upgrade()) else {
            return;
        };
        crate::running_bot::spawn(async move {
            inner.answer_work(&engine, record).await;
            drop(permit);
        });
    }
}

impl Inner {
    /// Tells a lead kept awake by outstanding work to look again, after the hub settled that work
    /// (a lane ended, a question was answered). Its idle window then starts afresh, so the lead
    /// sleeps once the new window ends with nothing outstanding.
    pub(super) fn poke(&self) {
        self.note_activity();
    }

    pub(super) fn lead_activity(&self) -> Option<Arc<dyn LeadActivity>> {
        self.lead_activity
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Why the lead must stay awake, or `None` when nothing is outstanding. Without an installed
    /// source nothing is known to be outstanding (tests and unsupervised use).
    pub(super) async fn outstanding(&self) -> Result<Option<&'static str>, HubError> {
        match self.lead_activity() {
            Some(activity) => activity.outstanding().await,
            None => Ok(None),
        }
    }

    /// Resolves once the lead has been idle for `window` with nothing outstanding, so it may
    /// sleep. Every turn start and end, and every [`MhcSupervisor::poke_lead`], restarts the
    /// window. While a turn runs, or while work is outstanding, no timer is armed at all: the
    /// check waits for the next activity instead. A busy lead therefore never polls its database,
    /// and a paused tokio clock never spins on a timer that re-arms itself.
    pub(super) async fn idle_window_elapsed(&self, window: Duration) -> bool {
        // Subscribed before anything is checked: a bump that arrives between a check and a wait is
        // still seen by the next `changed()`.
        let mut activity = self.activity.subscribe();
        loop {
            let seen = *activity.borrow_and_update();
            if self.is_stopped() {
                return false;
            }
            if self.in_flight.load(Ordering::SeqCst) > 0 {
                // A turn (and any dialog inside it) runs: its end restarts the window.
                if activity.changed().await.is_err() {
                    return false;
                }
                continue;
            }
            let deadline = tokio::time::Instant::now() + window;
            let elapsed = tokio::select! {
                biased;
                changed = activity.changed() => {
                    if changed.is_err() {
                        return false;
                    }
                    false
                }
                () = tokio::time::sleep_until(deadline) => true,
            };
            if !elapsed {
                continue;
            }
            if self.is_stopped() {
                return false;
            }
            if self.in_flight.load(Ordering::SeqCst) > 0 {
                continue;
            }
            if *activity.borrow() != seen {
                // A turn started or ended inside this window: it restarts.
                continue;
            }
            match self.outstanding().await {
                Ok(None) => return true,
                Ok(Some(reason)) => {
                    tracing::debug!(reason, "the lead stays awake: work is outstanding");
                }
                Err(error) => {
                    tracing::warn!(
                        %error,
                        "the lead stays awake: its outstanding work could not be read"
                    );
                }
            }
            // Work is outstanding: no timer is armed until something changes, so a busy lead
            // never polls its database and a paused clock never spins on a re-armed timer.
            if activity.changed().await.is_err() {
                return false;
            }
        }
    }

    /// Ends the lead engine after an idle stretch, keeping every session: the process is gone
    /// (no resident cost) and the next use relaunches it and resumes the same durable sessions.
    /// A hub-chosen sleep is not an engine fault and schedules no relaunch backoff.
    pub(super) async fn sleep_if_idle(&self, engine: &Arc<Engine>) -> bool {
        let mut state = self.engine.lock().await;
        // Checked under the engine lock: a turn bumps `in_flight` before it asks for the engine,
        // so a turn that started while the window ran is seen here, and an engine that ended on
        // its own is left to the exit path that records it.
        if self.in_flight.load(Ordering::SeqCst) > 0 || self.is_stopped() || engine.client.is_gone()
        {
            return false;
        }
        let current = state.current.clone();
        if !current
            .as_ref()
            .is_some_and(|current| Arc::ptr_eq(current, engine))
        {
            return false;
        }
        state.current = None;
        engine.terminate(SHUTDOWN_GRACE).await;
        if let Some(pid) = engine.pid {
            self.profile.forget_pid(pid);
        }
        // No backoff and no fault: this exit is the hub's, not the engine's.
        state.retry_at = None;
        state.last_fault = None;
        state.backoff = MIN_BACKOFF;
        self.health.send_modify(|health| {
            if health.generation != engine.generation {
                return;
            }
            health.state = HealthState::Sleeping;
            health.pid = None;
            health.fault = None;
            health.detail = Some(SLEEP_DETAIL.to_owned());
        });
        drop(state);
        tracing::info!(
            generation = engine.generation,
            idle_secs = self
                .profile
                .config
                .idle_sleep
                .map_or(0, |window| window.as_secs()),
            "mhc supervisor engine slept after an idle stretch; its sessions are kept"
        );
        true
    }

    /// Watches one engine until the hub ends it (`Slept`) or it ends on its own (`Ended`). The
    /// two are one race: an engine that closes its transport is never slept, and an engine the
    /// hub slept is never recorded as an exit.
    pub(super) async fn watch_lead(self: Arc<Self>, engine: Arc<Engine>) -> LeadWatch {
        let Some(window) = self.profile.config.idle_sleep else {
            engine.client.closed().await;
            return LeadWatch::Ended;
        };
        loop {
            let elapsed = tokio::select! {
                biased;
                () = engine.client.closed() => return LeadWatch::Ended,
                elapsed = self.idle_window_elapsed(window) => elapsed,
            };
            if !elapsed {
                return LeadWatch::Ended;
            }
            if self.sleep_if_idle(&engine).await {
                return LeadWatch::Slept;
            }
            if engine.client.is_gone() || self.is_stopped() {
                return LeadWatch::Ended;
            }
            let current = self.engine.lock().await.current.clone();
            if !current
                .as_ref()
                .is_some_and(|current| Arc::ptr_eq(current, &engine))
            {
                return LeadWatch::Ended;
            }
        }
    }

    /// Ends the current engine if the runtime is still stopped once the engine lock is held
    /// (a newer generation may have taken over meanwhile; then nothing happens).
    pub(super) async fn stop_engine(&self) {
        let mut state = self.engine.lock().await;
        if !self.is_stopped() {
            return;
        }
        state.retry_at = None;
        state.last_fault = None;
        state.backoff = MIN_BACKOFF;
        if let Some(engine) = state.current.take() {
            engine.terminate(SHUTDOWN_GRACE).await;
            self.note_exit(&engine, None);
        }
        // Still under the engine lock: a successor launch cannot be overwritten as stopped.
        self.health.send_modify(|health| {
            health.state = HealthState::Stopped;
            health.pid = None;
            health.fault = None;
            health.detail = Some("stopped with the hub".to_owned());
        });
        drop(state);
        tracing::info!("mhc supervisor engine stopped with the hub");
    }

    /// The lowest free decision slot. A permit guarantees one is free.
    pub(super) fn take_slot(&self) -> usize {
        let mut free = self.free_slots();
        free.sort_unstable_by(|a, b| b.cmp(a));
        free.pop().unwrap_or_else(|| {
            tracing::error!("a decision slot permit was held with no free slot");
            0
        })
    }

    /// The current engine, launching it when there is none. Within the backoff window after a
    /// failed launch or an early exit the last fault is returned without another launch.
    pub(super) async fn engine(self: &Arc<Self>) -> Result<Arc<Engine>, SupervisorFault> {
        let mut state = self.engine.lock().await;
        if self.is_stopped() {
            if let Some(engine) = state.current.take() {
                engine.terminate(SHUTDOWN_GRACE).await;
                self.note_exit(&engine, None);
            }
            return Err(SupervisorFault::not_running(
                "the supervisor engine stopped with the hub",
            ));
        }
        if let Some(engine) = state.current.clone() {
            if !engine.client.is_gone() {
                return Ok(engine);
            }
            state.current = None;
            engine.terminate(SHUTDOWN_GRACE).await;
            self.record_exit(&mut state, &engine);
        }
        if let (Some(retry_at), Some(fault)) = (state.retry_at, state.last_fault.clone()) {
            if tokio::time::Instant::now() < retry_at {
                return Err(fault);
            }
        }
        let generation = state.generation + 1;
        match self.launch(generation).await {
            Ok(engine) => {
                state.generation = generation;
                state.current = Some(engine.clone());
                state.last_fault = None;
                state.retry_at = None;
                // The backoff resets once this engine has run for STABLE_UPTIME (record_exit),
                // so an engine that keeps exiting right after its launch still backs off.
                tracing::info!(generation, pid = ?engine.pid, server_version = ?engine.info.server_version, "mhc supervisor engine is ready");
                self.health.send_replace(SupervisorHealth {
                    state: HealthState::Ready,
                    generation,
                    pid: engine.pid,
                    capabilities: engine.info.capabilities.clone(),
                    server_version: engine.info.server_version.clone(),
                    fault: None,
                    detail: None,
                    queued_decisions: 0,
                });
                self.health.send_modify(|health| {
                    health.queued_decisions = self.queued.load(Ordering::SeqCst);
                });
                Ok(engine)
            }
            Err(fault) => {
                if self.is_stopped() {
                    // Stopped while waiting for the profile lock: nothing launched, and the
                    // stop owns the health state, so no backoff or degraded state is recorded.
                    return Err(fault);
                }
                tracing::warn!(%fault, "mhc supervisor engine is degraded; no automatic action runs");
                state.last_fault = Some(fault.clone());
                state.retry_at = Some(tokio::time::Instant::now() + state.backoff);
                state.backoff = (state.backoff * 2).min(MAX_BACKOFF);
                self.health.send_modify(|health| {
                    health.state = HealthState::Degraded;
                    health.pid = None;
                    health.fault = Some(fault.clone());
                });
                Err(fault)
            }
        }
    }

    pub(super) async fn launch(
        self: &Arc<Self>,
        generation: u64,
    ) -> Result<Arc<Engine>, SupervisorFault> {
        let lock = self.acquire_profile_lock().await?;
        // The lock wait can last SHUTDOWN_GRACE + drain + KILL_WAIT; a runtime stopped
        // meanwhile launches nothing.
        if self.is_stopped() {
            drop(lock);
            return Err(SupervisorFault::not_running(
                "the supervisor engine stopped with the hub",
            ));
        }
        // Under the profile lock, reap any orphaned `mhc` left behind by a dead previous hub
        // before launching the replacement.
        if self
            .profile
            .read_pid_record()
            .is_some_and(|record| record.owner_pid != std::process::id())
        {
            let profile = self.profile.clone();
            let _ = crate::running_bot::spawn_blocking(move || profile.reap_stale_pid()).await;
        }
        // Another supervisor process may have written the store while it owned the profile.
        self.store().reload();
        let pending_store = pending::PendingStore::new(self.profile.state_dir());
        if let Ok(reconciled) = pending_store.reconcile_on_start("engine launch").await {
            if !reconciled.is_empty() {
                let (recoverable, interrupted): (Vec<_>, Vec<_>) =
                    reconciled.iter().partition(|turn| turn.is_recoverable());
                tracing::info!(
                    recoverable = recoverable.len(),
                    interrupted = interrupted.len(),
                    "reconciled pending turns on engine launch"
                );
            }
        }
        let Launched {
            reader,
            writer,
            pid,
            exited,
            kill,
        } = self.launcher.launch(&self.profile).await?;
        let owned = exited.is_some();
        let (exit_tx, exit_rx) = watch::channel(false);
        if let Some(exited) = exited {
            crate::running_bot::spawn(async move {
                let status = exited.await;
                tracing::info!(?status, "mhc supervisor engine process was reaped");
                exit_tx.send_replace(true);
            });
        }
        let (client, work) =
            StdioClient::start(reader, writer, self.profile.config.timeouts.max_line_bytes);
        let checked = handshake(&client, &self.profile).await;
        let mut engine = Engine {
            client,
            generation,
            pid,
            info: ProtocolInfo {
                protocol_version: 0,
                server_version: None,
                capabilities: Vec::new(),
            },
            handles: Mutex::new(HashMap::new()),
            owned,
            kill: Mutex::new(kill),
            exited: exit_rx,
            lock: Mutex::new(Some(lock)),
            launched_at: tokio::time::Instant::now(),
        };
        match checked {
            Ok(info) => {
                // Sessions read the contract from the profile when they open, so it matches
                // what this engine can do before the first one does: the follow-up rule only
                // for an engine that sends `correct`.
                let profile = self.profile.clone();
                let advertised = info.capabilities.clone();
                match crate::running_bot::spawn_blocking(move || {
                    profile.write_instructions(&advertised)
                })
                .await
                {
                    Ok(Ok(())) => {}
                    Ok(Err(error)) => {
                        tracing::warn!(%error, "the engine contract was not written for its capabilities")
                    }
                    Err(error) => {
                        tracing::warn!(%error, "the engine contract was not written for its capabilities")
                    }
                }
                engine.info = info;
            }
            Err(fault) => {
                // Nothing was sent past the handshake; the process is ended and reaped before
                // the profile lock is released.
                engine.terminate(SHUTDOWN_GRACE).await;
                if let Some(pid) = pid {
                    self.profile.forget_pid(pid);
                }
                return Err(fault);
            }
        }
        let engine = Arc::new(engine);
        crate::running_bot::spawn(serve_work(
            Arc::downgrade(self),
            Arc::downgrade(&engine),
            work,
        ));
        Ok(engine)
    }

    /// Takes the cross-process profile lock, waiting while another supervisor (a handover's
    /// retiring daemon) still owns the engine profile: at least [`SHUTDOWN_GRACE`] plus the
    /// abort drain plus [`KILL_WAIT`]. Past that the launch fails as
    /// [`SupervisorFault::ProfileBusy`] with nothing launched or sent.
    pub(super) async fn acquire_profile_lock(&self) -> Result<ProfileLock, SupervisorFault> {
        let wait = SHUTDOWN_GRACE + self.profile.config.timeouts.drain + KILL_WAIT;
        let deadline = tokio::time::Instant::now() + wait;
        let mut waiting = false;
        loop {
            match self.profile.try_lock() {
                Ok(Some(lock)) => return Ok(lock),
                Ok(None) => {}
                Err(error) => {
                    return Err(SupervisorFault::launch(&format!(
                        "the profile lock {} could not be taken: {error}",
                        self.profile.lock_path().display()
                    )))
                }
            }
            let now = tokio::time::Instant::now();
            if now >= deadline {
                return Err(SupervisorFault::profile_busy(&format!(
                    "another supervisor still owns {} after {}s",
                    self.profile.lock_path().display(),
                    wait.as_secs()
                )));
            }
            if !waiting {
                waiting = true;
                tracing::info!(lock = %self.profile.lock_path().display(), "another supervisor owns the engine profile; the launch waits for it to end");
                self.health.send_modify(|health| {
                    health.state = HealthState::Waiting;
                    health.pid = None;
                });
            }
            tokio::time::sleep(PROFILE_LOCK_POLL.min(deadline.saturating_duration_since(now)))
                .await;
        }
    }

    /// Marks the engine exited in health. `fault` is set when the exit counts as a failed
    /// launch ([`Self::record_exit`]), so a reader of health alone (the Slack gate) sees that
    /// the next use waits out the backoff instead of relaunching.
    pub(super) fn note_exit(&self, engine: &Engine, fault: Option<SupervisorFault>) {
        let reason = engine
            .client
            .gone_reason()
            .unwrap_or_else(|| "engine transport ended".to_owned());
        tracing::warn!(generation = engine.generation, pid = ?engine.pid, reason = %redact(&reason), "mhc supervisor engine exited; only unwritten owner turns are resent");
        if let Some(pid) = engine.pid {
            self.profile.forget_pid(pid);
        }
        self.health.send_modify(|health| {
            if health.generation == engine.generation && health.state == HealthState::Ready {
                health.state = HealthState::Exited;
                health.pid = None;
                health.detail = Some(redact(&reason));
                health.fault = fault;
            }
        });
    }

    pub(super) async fn engine_gone(&self, engine: &Arc<Engine>) {
        let mut state = self.engine.lock().await;
        if state
            .current
            .as_ref()
            .is_some_and(|current| Arc::ptr_eq(current, engine))
        {
            state.current = None;
            engine.terminate(SHUTDOWN_GRACE).await;
            self.record_exit(&mut state, engine);
        }
    }

    /// Notes an engine that exited on its own. One that exited within [`STABLE_UPTIME`] of its
    /// launch counts as a failed launch: the next launch waits out the backoff, which doubles.
    /// Its fault is kept in health until a launch succeeds. One that ran longer resets the
    /// backoff and leaves health without a fault, so its next use relaunches it.
    pub(super) fn record_exit(&self, state: &mut EngineState, engine: &Engine) {
        let uptime = engine.launched_at.elapsed();
        if uptime >= STABLE_UPTIME {
            self.note_exit(engine, None);
            state.backoff = MIN_BACKOFF;
            return;
        }
        let reason = engine
            .client
            .gone_reason()
            .unwrap_or_else(|| "engine transport ended".to_owned());
        let fault = SupervisorFault::engine_exited(&format!(
            "the engine exited {}s after its launch: {reason}",
            uptime.as_secs()
        ));
        tracing::warn!(%fault, backoff_secs = state.backoff.as_secs(), "mhc supervisor engine exited early; the relaunch backs off");
        self.note_exit(engine, Some(fault.clone()));
        state.last_fault = Some(fault);
        state.retry_at = Some(tokio::time::Instant::now() + state.backoff);
        state.backoff = (state.backoff * 2).min(MAX_BACKOFF);
    }

    pub(super) async fn retry_delay(&self) -> Duration {
        let state = self.engine.lock().await;
        state
            .retry_at
            .map(|at| at.saturating_duration_since(tokio::time::Instant::now()))
            .unwrap_or(MIN_BACKOFF)
            .max(Duration::from_secs(1))
    }

    pub(super) fn lead_recovery(&self) -> Option<String> {
        self.lead_recovery
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub(super) fn set_lead_recovery(&self, summary: String) {
        *self
            .lead_recovery
            .write()
            .unwrap_or_else(PoisonError::into_inner) = Some(summary);
    }

    /// Rebuilds the lead's recovery summary after a compaction, so the next session open
    /// carries the lanes as they are now rather than as they were at startup.
    pub(super) async fn refresh_lead_recovery(&self) {
        let pool = self
            .usage
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let Some((pool, _)) = pool else {
            return;
        };
        match crate::lanes::reconcile::build_lead_recovery_summary(&pool).await {
            Ok(summary) => {
                if let Err(error) =
                    crate::lanes::reconcile::persist_lead_recovery_summary(&pool, &summary).await
                {
                    tracing::warn!(%error, "the lead recovery summary was not persisted after compaction");
                }
                // A lead compaction is the other moment the owner-message log is digested.
                crate::supervisor::owner_memory::request_digest(&pool).await;
                self.set_lead_recovery(summary);
            }
            Err(error) => {
                tracing::warn!(%error, "the lead recovery summary was not rebuilt after compaction")
            }
        }
    }
}
