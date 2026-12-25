use super::*;

impl Inner {
    /// The routing handle of a role's session: the live one, a resumed persisted one, or a new
    /// one. A resumed session must return the persisted identity or it is closed and refused.
    pub(super) async fn session(
        &self,
        engine: &Engine,
        spec: &RoleSpec,
        chosen: Option<&(String, String)>,
    ) -> Result<OpenSession, SupervisorFault> {
        // The lead opens with the recovery summary the hub built, refreshed after compaction.
        let mut scoped = spec.clone();
        if scoped.role == "conversation" {
            if let Some(summary) = self.lead_recovery() {
                scoped
                    .context
                    .insert("recovery_summary".to_owned(), summary);
            }
        }
        let spec = &scoped;
        // Checked before any command: a role the engine cannot scope opens nothing.
        let missing = self
            .profile
            .missing_role_capabilities(spec, &engine.info.capabilities);
        if !missing.is_empty() {
            return Err(SupervisorFault::Capability { missing });
        }
        if spec.durable {
            if let Some(open) = engine.live_handle(&spec.key) {
                return self.on_model(engine, spec, open, chosen).await;
            }
        }
        let persisted = if spec.durable {
            self.store().get(&spec.key).cloned()
        } else {
            None
        };
        let durable_id = persisted
            .as_ref()
            .map(|session| session.durable_session_id.clone())
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
        let resume_path = persisted
            .as_ref()
            .and_then(|session| session.session_file.clone())
            .filter(|file| {
                let present = Path::new(file).is_file();
                if !present {
                    tracing::warn!(role = %spec.key, "the persisted supervisor session file is gone; the identity reopens without history");
                }
                present
            });
        let command = self
            .profile
            .open_session_command(spec, &durable_id, resume_path.as_deref());
        let data = engine
            .client
            .request(command, self.profile.config.timeouts.request)
            .await
            .map_err(|error| request_fault("open_session", error))?;
        let handle = data
            .get("sessionId")
            .and_then(Value::as_str)
            .filter(|handle| !handle.is_empty())
            .ok_or_else(|| SupervisorFault::protocol("open_session reply has no sessionId"))?
            .to_owned();
        let state = data.get("state").cloned().unwrap_or(Value::Null);
        let returned = state
            .get("sessionId")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        if returned != durable_id {
            engine.client.close_session(&handle);
            tracing::warn!(role = %spec.key, "a resumed supervisor session returned another identity; it was refused");
            return Err(SupervisorFault::SessionMismatch {
                role: spec.key.clone(),
                expected: durable_id,
                actual: redact(&returned),
            });
        }
        let open = OpenSession {
            handle,
            durable_id,
            model: crate::model_policy::model_name(&state["model"]),
        };
        if spec.durable {
            let session_file = state
                .get("sessionFile")
                .and_then(Value::as_str)
                .filter(|file| Path::new(file).is_absolute())
                .map(str::to_owned);
            let persisted = PersistedSession {
                durable_session_id: open.durable_id.clone(),
                session_file,
                role: spec.role.to_owned(),
            };
            if let Err(error) = self.store().set(&spec.key, persisted) {
                tracing::warn!(%error, role = %spec.key, "the supervisor session identity was not persisted");
            }
            engine.handles().insert(spec.key.clone(), open.clone());
        }
        self.on_model(engine, spec, open, chosen).await
    }

    /// Moves a role's session onto the model `chosen` for this turn, or else onto the default
    /// model mhc's settings name now. A resumed
    /// session keeps the model it last ran on (mhc ignores the default, and any model named in
    /// `open_session`, for a session with history), so without this a role that once fell back,
    /// or was opened under an earlier default, stays on that model for good. A refused switch is
    /// logged and tried again on the next turn; the session answers on its own model meanwhile.
    /// A refused `chosen` model fails the turn: the owner asked for that model, not another one.
    async fn on_model(
        &self,
        engine: &Engine,
        spec: &RoleSpec,
        mut open: OpenSession,
        chosen: Option<&(String, String)>,
    ) -> Result<OpenSession, SupervisorFault> {
        let wanted = match chosen {
            Some(chosen) => Some(chosen.clone()),
            None => self.profile.default_model().await,
        };
        let Some((provider, model)) = &wanted else {
            return Ok(open);
        };
        let name = format!("{provider}/{model}");
        if open.model.as_deref() == Some(name.as_str()) {
            return Ok(open);
        }
        let command = json!({"type": "set_model", "sessionId": open.handle, "provider": provider, "modelId": model});
        match engine
            .client
            .request(command, self.profile.config.timeouts.request)
            .await
        {
            Ok(_) => {
                tracing::info!(role = %spec.key, from = ?open.model, to = %name, "a supervisor session changed model");
                open.model = Some(name);
                if spec.durable {
                    engine.handles().insert(spec.key.clone(), open.clone());
                }
            }
            Err(error) => {
                let fault = request_fault("set_model", error);
                if chosen.is_some() {
                    return Err(fault);
                }
                tracing::warn!(%fault, role = %spec.key, current = ?open.model, default = %name, "a supervisor session stays off the default model");
            }
        }
        Ok(open)
    }

    /// Runs one turn in its own task, which owns the lease until any abort drain is done.
    /// The caller gets the outcome as soon as it is known; dropping the caller aborts the turn.
    /// A turn that needs no cleanup releases its lease before the outcome is delivered, so the
    /// caller's next turn finds the same context free.
    pub(super) async fn run(
        self: Arc<Self>,
        role: SessionRole,
        message: String,
        lease: Lease,
        cancel: watch::Receiver<u64>,
        epoch: u64,
        deadline: Option<tokio::time::Instant>,
    ) -> TurnResult {
        match self
            .run_stream(
                role,
                message,
                TurnExtras::default(),
                lease,
                cancel,
                epoch,
                deadline,
                None,
                None,
                None,
            )
            .await
        {
            Ok(MhcStreamOutcome::Completed(reply)) => Ok(reply),
            Ok(MhcStreamOutcome::Cancelled { .. }) => Err(SupervisorFault::Cancelled),
            Err(fault) => Err(fault),
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn run_stream(
        self: Arc<Self>,
        role: SessionRole,
        message: String,
        extras: TurnExtras,
        lease: Lease,
        cancel: watch::Receiver<u64>,
        epoch: u64,
        deadline: Option<tokio::time::Instant>,
        turn_cancel: Option<crate::supervisor_chat::cancel::TurnCancelHandle>,
        generation_cancel: Option<watch::Receiver<bool>>,
        on_event: Option<Arc<dyn Fn(MhcStreamEvent) + Send + Sync>>,
    ) -> StreamTurnResult {
        if turn_cancel
            .as_ref()
            .is_some_and(crate::supervisor_chat::cancel::TurnCancelHandle::is_cancelled)
            || generation_cancel.as_ref().is_some_and(|rx| *rx.borrow())
        {
            return Ok(MhcStreamOutcome::Cancelled {
                partial_reply: String::new(),
            });
        }
        // The lead never sleeps while a turn (or a dialog inside one) runs, and the idle clock
        // restarts when it ends. The guard lives in the turn's task, so it covers the abort
        // drain too: the engine's stdin is never closed under a turn being drained.
        let awake = Awake::enter(self.clone());
        let spec = self.profile.role_spec(&role);
        // Only a conversation prompt that certainly never reached the engine is sent again here.
        // What a turn lost to a hub exit is resumed from its request
        // ([`crate::supervisor::obligations`]), not from the engine's side.
        let written = matches!(role, SessionRole::Conversation(_))
            .then(|| Arc::new(std::sync::atomic::AtomicBool::new(false)));
        let reached = |flag: &Option<Arc<std::sync::atomic::AtomicBool>>| {
            flag.as_ref().is_none_or(|flag| flag.load(Ordering::SeqCst))
        };
        let (sender, receiver) = oneshot::channel();
        let cause = crate::usage::current_cause();
        crate::running_bot::spawn(async move {
            let mut sender = sender;
            let mut cancel = cancel;
            let mut call = crate::usage::ModelCall::start(spec.role, &message, cause);
            let started = std::time::Instant::now();
            let mut retried = false;
            let (mut outcome, after) = loop {
                let (outcome, after) = self
                    .execute(
                        &spec,
                        &message,
                        &extras,
                        TurnLink {
                            cancel: &mut cancel,
                            epoch,
                            cancellable: spec.cancellable,
                            caller: &mut sender,
                            deadline,
                        },
                        &mut call,
                        written.as_ref(),
                        turn_cancel.clone(),
                        generation_cancel.clone(),
                        on_event.clone(),
                    )
                    .await;
                let retry = !retried
                    && matches!(&outcome, Err(SupervisorFault::EngineExited { .. }))
                    && !reached(&written)
                    && !self.is_stopped();
                if !retry {
                    break (outcome, after);
                }
                retried = true;
                if let Some(after) = after {
                    let old_engine = after.engine.clone();
                    self.finish(&spec, after).await;
                    self.engine_gone(&old_engine).await;
                } else {
                    let current = self.engine.lock().await.current.clone();
                    if let Some(engine) = current {
                        self.engine_gone(&engine).await;
                    }
                }
            };
            if written.is_some() && reached(&written) {
                if let Err(SupervisorFault::EngineExited { detail }) = &outcome {
                    let prefix = crate::locale::current().pick(
                        crate::meta::omo_client::ENGINE_RESTARTED_PREFIX_KO,
                        crate::meta::omo_client::ENGINE_RESTARTED_PREFIX_EN,
                    );
                    outcome = Err(SupervisorFault::engine_exited(&format!(
                        "{prefix}: {detail}"
                    )));
                }
            }
            if matches!(&outcome, Err(SupervisorFault::EngineExited { .. })) {
                let current = self.engine.lock().await.current.clone();
                if let Some(engine) = current {
                    self.engine_gone(&engine).await;
                }
            }
            call.ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
            call.outcome = match &outcome {
                Ok(MhcStreamOutcome::Completed(_)) => "ok".to_owned(),
                Ok(MhcStreamOutcome::Cancelled { .. }) => {
                    SupervisorFault::Cancelled.code().to_owned()
                }
                Err(fault) => fault.code().to_owned(),
            };
            if call.cause.cause == crate::supervisor::memory_import::OMO_MEMORY_CAUSE {
                if let Err(fault) = self.meter_import(call).await {
                    outcome = Err(fault);
                }
            } else {
                self.meter(call);
            }
            match after {
                None => {
                    drop(lease);
                    // Released before the caller resumes, so the idle clock restarts in order:
                    // a caller that then waits out the window is not racing this drop.
                    drop(awake);
                    let _ = sender.send(outcome);
                }
                Some(after) => {
                    let _ = sender.send(outcome);
                    self.finish(&spec, after).await;
                    drop(awake);
                    drop(lease);
                }
            }
        });
        stream_turn_outcome(receiver.await)
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn execute(
        self: &Arc<Self>,
        spec: &RoleSpec,
        message: &str,
        extras: &TurnExtras,
        mut link: TurnLink<'_>,
        call: &mut crate::usage::ModelCall,
        written: Option<&Arc<std::sync::atomic::AtomicBool>>,
        turn_cancel: Option<crate::supervisor_chat::cancel::TurnCancelHandle>,
        mut generation_cancel: Option<watch::Receiver<bool>>,
        on_event: Option<Arc<dyn Fn(MhcStreamEvent) + Send + Sync>>,
    ) -> (StreamTurnResult, Option<Cleanup>) {
        if spec.cancellable && *link.cancel.borrow() != link.epoch {
            return (Err(SupervisorFault::Cancelled), None);
        }
        if turn_cancel
            .as_ref()
            .is_some_and(crate::supervisor_chat::cancel::TurnCancelHandle::is_cancelled)
            || generation_cancel.as_ref().is_some_and(|rx| *rx.borrow())
        {
            return (
                Ok(MhcStreamOutcome::Cancelled {
                    partial_reply: String::new(),
                }),
                None,
            );
        }
        // A fenced session gets no provider request at all: check before the engine is
        // acquired, so an overage signal in the previous turn cannot buy another turn.
        if let Some(pool) = self.spend_pool() {
            match crate::spend_guard::guard_request(&pool, &spec.key).await {
                crate::spend_guard::Guard::Fenced { reason } => {
                    return (Err(SupervisorFault::quota(reason)), None);
                }
                crate::spend_guard::Guard::Allow => {}
            }
        }
        let engine = tokio::select! {
            engine = self.engine() => engine,
            fault = link.interrupted() => return (Err(fault), None),
            () = turn_cancel_signal(turn_cancel.as_ref()) => {
                return (Ok(MhcStreamOutcome::Cancelled { partial_reply: String::new() }), None);
            }
            () = generation_cancel_signal(&mut generation_cancel) => {
                return (Ok(MhcStreamOutcome::Cancelled { partial_reply: String::new() }), None);
            }
        };
        // An engine that just exited is relaunched after its backoff; an owner's conversation
        // turn arriving inside that window waits for the relaunch once instead of answering
        // with an error. Nothing was sent to the exited engine, so this is not a
        // retransmission. Background roles keep failing fast.
        let engine = match engine {
            Ok(engine) => engine,
            Err(SupervisorFault::EngineExited { .. })
                if spec.role == "conversation" && !self.is_stopped() =>
            {
                let delay = self.retry_delay().await;
                tokio::select! {
                    () = tokio::time::sleep(delay) => {}
                    fault = link.interrupted() => return (Err(fault), None),
                    () = turn_cancel_signal(turn_cancel.as_ref()) => {
                        return (Ok(MhcStreamOutcome::Cancelled { partial_reply: String::new() }), None);
                    }
                    () = generation_cancel_signal(&mut generation_cancel) => {
                        return (Ok(MhcStreamOutcome::Cancelled { partial_reply: String::new() }), None);
                    }
                }
                let relaunched = tokio::select! {
                    engine = self.engine() => engine,
                    fault = link.interrupted() => return (Err(fault), None),
                    () = turn_cancel_signal(turn_cancel.as_ref()) => {
                        return (Ok(MhcStreamOutcome::Cancelled { partial_reply: String::new() }), None);
                    }
                    () = generation_cancel_signal(&mut generation_cancel) => {
                        return (Ok(MhcStreamOutcome::Cancelled { partial_reply: String::new() }), None);
                    }
                };
                match relaunched {
                    Ok(engine) => engine,
                    Err(fault) => return (Err(fault), None),
                }
            }
            Err(fault) => return (Err(fault), None),
        };
        let session = match self.session(&engine, spec, extras.model.as_ref()).await {
            Ok(session) => session,
            Err(fault) => return (Err(fault), None),
        };
        let handle = session.handle;
        let close = !spec.durable;
        // A durable role whose turn outcome is unknown reopens with a fresh handle.
        let reset = spec.durable;
        let mut events = match engine.client.subscribe(&handle) {
            Ok(events) => events,
            Err(error) => return (Err(request_fault("subscribe", error)), None),
        };
        // Read before the prompt is sent: this turn's work requests can only follow it.
        if let Some(live) = self.live().get_mut(&spec.key) {
            live.since = Some(engine.client.position());
        }
        let client = engine.client.clone();
        let mut command =
            json!({"type": "prompt", "sessionId": handle, "message": escape_command(message)});
        if !extras.images.is_empty() {
            command["images"] = extras.images.iter().map(image_content).collect();
        }
        let prompt = client.request_at_tracked(
            command,
            self.profile.config.timeouts.request,
            written.cloned(),
        );
        let accepted = tokio::select! {
            accepted = prompt => accepted,
            fault = link.interrupted() => {
                return (Err(fault), cleanup(engine, handle, events, true, close, reset));
            }
            () = turn_cancel_signal(turn_cancel.as_ref()) => {
                return (
                    Ok(MhcStreamOutcome::Cancelled { partial_reply: String::new() }),
                    cleanup(engine, handle, events, true, close, reset),
                );
            }
            () = generation_cancel_signal(&mut generation_cancel) => {
                return (
                    Ok(MhcStreamOutcome::Cancelled { partial_reply: String::new() }),
                    cleanup(engine, handle, events, true, close, reset),
                );
            }
        };
        let (data, accepted_at) = match accepted {
            Ok(accepted) => accepted,
            // No answer in time: the engine may still accept the prompt later, so the outcome
            // is unknown. The turn is aborted and drained, and the role reopens clean.
            Err(RequestError::Timeout) => {
                return (
                    Err(SupervisorFault::timeout("prompt")),
                    cleanup(engine, handle, events, true, close, reset),
                );
            }
            Err(error) => {
                let unknown = matches!(
                    &error,
                    RequestError::Refused { code: Some(code), .. }
                        if code == "unknown_session" || code == "session_closing"
                );
                if unknown {
                    engine.forget(&spec.key);
                }
                let fault = if call.cause.cause
                    == crate::supervisor::memory_import::OMO_MEMORY_CAUSE
                    && spec.role == "owner_ingest"
                    && compaction::refused(&error)
                {
                    // Admission was refused: no provider turn ran, so its spend is known zero.
                    call.usage.input = None;
                    call.usage.output = None;
                    match compaction::wait(
                        &engine,
                        &handle,
                        &mut events,
                        self.profile.config.timeouts.request,
                    )
                    .await
                    {
                        Ok(()) => {
                            self.refresh_lead_recovery().await;
                            request_fault("prompt", error)
                        }
                        Err(fault) => fault,
                    }
                } else {
                    request_fault("prompt", error)
                };
                engine.client.unsubscribe(&handle);
                return (
                    Err(fault),
                    cleanup(engine, handle, events, false, close, false),
                );
            }
        };
        // Only a started turn produces this prompt's answer. A queued prompt would collect an
        // earlier turn's events; a handled one (a command) runs no turn at all.
        let disposition = data
            .get("disposition")
            .and_then(Value::as_str)
            .unwrap_or("unreported");
        if disposition != "started" {
            let fault = SupervisorFault::protocol(&format!(
                "the engine reported the prompt as {disposition}, not started; it was aborted"
            ));
            return (
                Err(fault),
                cleanup(engine, handle, events, true, close, reset),
            );
        }
        let limit = tokio::time::Instant::now() + self.profile.config.timeouts.turn;
        link.deadline = Some(link.deadline.map_or(limit, |deadline| deadline.min(limit)));
        // Whatever ends the loop, what the engine reported so far is metered.
        struct Meter<'a> {
            call: &'a mut crate::usage::ModelCall,
            collector: TurnCollector,
        }
        impl Drop for Meter<'_> {
            fn drop(&mut self) {
                self.call.usage = self.collector.usage;
                self.call.provider = self.collector.provider.take();
                self.call.model = self.collector.model.take();
            }
        }
        let goal_lane = match self.spend_pool() {
            Some(pool) => match call.cause.goal_id.as_deref() {
                Some(goal) => crate::spend_guard::lane_of_goal(&pool, goal)
                    .await
                    .ok()
                    .flatten(),
                None => None,
            },
            None => None,
        };
        let pinned = match (&self.spend_pool(), &goal_lane) {
            (Some(pool), Some(lane)) => crate::spend_guard::pinned_model(pool, lane)
                .await
                .ok()
                .flatten(),
            _ => None,
        };
        let mut meter = Meter {
            call,
            collector: TurnCollector {
                pinned,
                on_event,
                ..TurnCollector::default()
            },
        };
        let collector = &mut meter.collector;
        loop {
            tokio::select! {
                fault = link.interrupted() => {
                    return (Err(fault), cleanup(engine, handle, events, true, close, false));
                }
                () = turn_cancel_signal(turn_cancel.as_ref()) => {
                    let partial_reply = std::mem::take(&mut collector.partial_text);
                    return (
                        Ok(MhcStreamOutcome::Cancelled { partial_reply }),
                        cleanup(engine, handle, events, true, close, false),
                    );
                }
                () = generation_cancel_signal(&mut generation_cancel) => {
                    let partial_reply = std::mem::take(&mut collector.partial_text);
                    return (
                        Ok(MhcStreamOutcome::Cancelled { partial_reply }),
                        cleanup(engine, handle, events, true, close, false),
                    );
                }
                event = events.recv() => {
                    let Some(event) = event else {
                        let reason = engine.client.gone_reason().unwrap_or_else(|| "engine transport ended".to_owned());
                        return (Err(SupervisorFault::engine_exited(&reason)), None);
                    };
                    if let Some(reply) = ui_cancellation(&event) {
                        let _ = engine.client.send(&reply);
                    }
                    if let Some(decision) = crate::spend_guard::classify(&event) {
                        let _ = engine.client.send(&crate::spend_guard::cancel_reply(event.get("id")));
                        self.record_spend_offer(&spec.key, decision, &event);
                        return (
                            Err(SupervisorFault::provider(crate::spend_guard::RefusalError::of(decision).message)),
                            cleanup(engine, handle, events, true, close, false),
                        );
                    }
                    if crate::spend_guard::is_overage_signal(&event) {
                        self.fence_overage(&spec.key, &event);
                        return (
                            Err(SupervisorFault::quota("provider overage signal; the session is fenced before the next request")),
                            cleanup(engine, handle, events, true, close, false),
                        );
                    }
                    if crate::spend_guard::is_quota_exhausted(&event) {
                        match goal_lane.as_deref() {
                            Some(lane) => self.mark_lane_quota_blocked(lane, &event),
                            None => self.mark_quota_blocked(&spec.key, &event),
                        }
                    }
                    // Emitted before this prompt was started: the tail of a turn the engine
                    // ran on its own (an extension's triggered message) that this prompt
                    // waited behind. Its answer is not this prompt's.
                    if before_start(&event, accepted_at) {
                        continue;
                    }
                    match collector.observe(&event) {
                        Step::More => {}
                        Step::Settled(result) => {
                            engine.client.unsubscribe(&handle);
                            return (
                                result.map(MhcStreamOutcome::Completed),
                                cleanup(engine, handle, events, false, close, false),
                            );
                        }
                        Step::Closed(reason) => {
                            engine.forget(&spec.key);
                            engine.client.forget_closed(&handle);
                            engine.client.unsubscribe(&handle);
                            return (Err(SupervisorFault::session_closed(&reason)), None);
                        }
                        Step::Refuse(fault) => {
                            return (Err(fault), cleanup(engine, handle, events, true, close, false));
                        }
                    }
                }
            }
        }
    }

    /// Aborts and drains a turn its caller no longer waits for, then closes a one-shot context.
    /// A context that does not settle in time, or whose turn outcome is unknown (`reset`), is
    /// dropped and closed, so its next use resumes cleanly with a fresh handle. A durable role
    /// also drops its persisted session: an engine session left in waiting_human/interrupted_run
    /// by an aborted turn answers no later prompt (todo12), so resuming it would wedge the role
    /// for good. Its next turn opens a fresh durable identity with no session file to resume.
    pub(super) async fn finish(&self, spec: &RoleSpec, after: Cleanup) {
        let Cleanup {
            engine,
            handle,
            mut events,
            abort,
            close,
            reset,
        } = after;
        let settled = if abort {
            let _ = engine
                .client
                .send(&json!({"type": "abort", "sessionId": handle}));
            tokio::time::timeout(self.profile.config.timeouts.drain, async {
                while let Some(event) = events.recv().await {
                    if let Some(reply) = ui_cancellation(&event) {
                        let _ = engine.client.send(&reply);
                    }
                    match event.get("type").and_then(Value::as_str) {
                        Some("agent_settled") => return true,
                        Some("session_closed") => return false,
                        _ => {}
                    }
                }
                false
            })
            .await
            .unwrap_or(false)
        } else {
            true
        };
        if (reset || !settled) && !close {
            engine.forget(&spec.key);
            self.discard_persisted(&spec.key);
            engine.client.close_session(&handle);
        }
        engine.client.unsubscribe(&handle);
        if close {
            engine.client.close_session(&handle);
        }
    }

    /// Drops a role's persisted session binding, if any, and logs a failure to persist the
    /// drop: the next open would otherwise resume the same stuck session file.
    pub(super) fn discard_persisted(&self, key: &str) {
        if let Err(error) = self.store().remove(key) {
            tracing::warn!(%error, role = key, "a dropped supervisor session identity was not persisted");
        }
    }

    /// Answers one typed work request. The scope comes from the hub's own record of which
    /// conversation owns the emitting session; a request from any other session is rejected.
    pub(super) async fn answer_work(&self, engine: &Engine, record: Value) {
        let data = record.get("data").cloned().unwrap_or(Value::Null);
        let Some(request_id) = data
            .get("requestId")
            .and_then(Value::as_str)
            .map(str::to_owned)
        else {
            tracing::warn!("a supervisor work request without a requestId was ignored");
            return;
        };
        let durable = data
            .get("sessionId")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let routed = record
            .get("sessionId")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let owner = {
            let handles = engine.handles();
            handles
                .iter()
                .find(|(key, open)| key.starts_with("conversation-") && open.durable_id == durable)
                .map(|(key, open)| (key.clone(), open.handle.clone()))
        };
        let scope = owner.as_ref().and_then(|(key, handle)| {
            if routed.as_deref().is_some_and(|routed| routed != handle) {
                return None;
            }
            self.conversations()
                .get(key)
                .map(|(scope, _)| scope.clone())
        });
        let position = record
            .get(WORK_SEQUENCE_FIELD)
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let turn = owner.as_ref().and_then(|(key, _)| {
            self.live()
                .get(key)
                .filter(|live| live.since.is_some_and(|since| position > since))
                .map(|live| live.token)
        });
        let reply = match scope {
            None => Err(WorkToolRejection::new(
                "SUPERVISOR_WORK_SCOPE",
                "the request did not come from a supervisor conversation",
            )),
            Some(scope) => match (turn, parse_work_call(&data)) {
                (None, _) => Err(WorkToolRejection::new(
                    "SUPERVISOR_WORK_STALE",
                    "the request did not come from the conversation's current turn",
                )),
                (Some(_), Err(rejection)) => Err(rejection),
                (Some(turn), Ok(call)) => {
                    self.work_handler()
                        .handle(WorkToolRequest {
                            request_id: request_id.clone(),
                            engine_corrects: crate::meta::mhc_profile::engine_corrects(
                                &engine.info.capabilities,
                            ),
                            scope,
                            turn,
                            call,
                        })
                        .await
                }
            },
        };
        if let Err(rejection) = &reply {
            if matches!(
                rejection.code.as_str(),
                "SUPERVISOR_WORK_STALE" | "SUPERVISOR_WORK_SCOPE"
            ) {
                tracing::info!(
                    code = %rejection.code,
                    conversation = owner.as_ref().map_or("-", |(key, _)| key.as_str()),
                    request_id = %request_id,
                    "a supervisor work request was refused"
                );
            }
        }
        let Some(handle) = routed.or_else(|| owner.map(|(_, handle)| handle)) else {
            tracing::warn!("a supervisor work request names no session to answer");
            return;
        };
        let data = match reply {
            Ok(result) => json!({"requestId": request_id, "ok": true, "result": result}),
            Err(rejection) => json!({
                "requestId": request_id,
                "ok": false,
                "error": {"code": rejection.code, "message": rejection.message},
            }),
        };
        let command = json!({
            "type": "extension_request",
            "sessionId": handle,
            "name": WORK_REPLY_REQUEST,
            "data": data,
        });
        if let Err(error) = engine
            .client
            .request(command, self.profile.config.timeouts.request)
            .await
        {
            tracing::warn!(fault = %request_fault("extension_request", error), "a supervisor work reply was not delivered");
        }
    }
}

/// The engine's image content block for one attached image.
fn image_content(image: &crate::harness::TurnImage) -> Value {
    use base64::Engine as _;
    json!({
        "type": "image",
        "data": base64::engine::general_purpose::STANDARD.encode(&image.bytes),
        "mimeType": image.mime,
    })
}
