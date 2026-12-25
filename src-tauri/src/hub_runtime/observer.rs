use super::*;

/// The hub also relays a person's own words into panes over the owner socket: a Slack approval
/// click, a chat message, a reply in a lane thread. Those are the person typing, not the supervisor.
pub(super) fn relayed_from_a_person(request_id: Option<&str>) -> bool {
    ferryx_hub::goals::turns::relayed_from_a_person(request_id)
}

impl KeystrokeBursts {
    pub(super) fn admit(&self, session_id: &str, now_ms: u64) -> bool {
        let window = crate::agent_control::policy::HUMAN_TYPING_WINDOW_MS;
        let mut recorded = self.recorded_at.lock();
        // Only stamps inside the window can still coalesce, so the map stays as small as the
        // set of panes typed into just now.
        recorded.retain(|_, at| now_ms.saturating_sub(*at) < window);
        if recorded.contains_key(session_id) {
            return false;
        }
        recorded.insert(session_id.to_owned(), now_ms);
        true
    }
}

pub(super) static KEYSTROKE_BURSTS: std::sync::LazyLock<KeystrokeBursts> =
    std::sync::LazyLock::new(KeystrokeBursts::default);

/// One human_correction turn, with no text, for the first note of a typing burst on a lane's
/// pane. Returns whether a turn was recorded.
pub(super) async fn record_human_keystrokes(
    pool: &ferryx_hub::goals::SqlitePool,
    bursts: &KeystrokeBursts,
    session_id: &str,
    now_ms: u64,
) -> Result<bool, HubError> {
    if !bursts.admit(session_id, now_ms) {
        return Ok(false);
    }
    Ok(
        ferryx_hub::goals::turns::record_keystroke_turn(pool, session_id)
            .await?
            .is_some(),
    )
}

/// The live lane whose pane is `session_id` on the paired host `host_id`. A pane id is only
/// unique on its own machine, so a standby's forwarded note matches the lane the holder bound
/// under that host, never a lane of the holder's own panes.
pub(super) async fn lane_of_host_session(
    pool: &ferryx_hub::goals::SqlitePool,
    host_id: &str,
    session_id: &str,
) -> Result<Option<String>, HubError> {
    for lane in ferryx_hub::lanes::supervised::supervised_lanes(pool).await? {
        if lane.session_id.as_deref() != Some(session_id) {
            continue;
        }
        if ferryx_hub::lanes::state::lane_host(pool, &lane.key)
            .await?
            .as_deref()
            == Some(host_id)
        {
            return Ok(Some(lane.key));
        }
    }
    Ok(None)
}

/// [`record_human_keystrokes`] for a standby's pane: the burst and the lane are those of
/// `session_id` on the paired host `host_id`.
pub(super) async fn record_forwarded_keystrokes(
    pool: &ferryx_hub::goals::SqlitePool,
    bursts: &KeystrokeBursts,
    host_id: &str,
    session_id: &str,
    now_ms: u64,
) -> Result<bool, HubError> {
    if !bursts.admit(&format!("{host_id} {session_id}"), now_ms) {
        return Ok(false);
    }
    let Some(lane_key) = lane_of_host_session(pool, host_id, session_id).await? else {
        return Ok(false);
    };
    ferryx_hub::goals::turns::record_turn(
        pool,
        &lane_key,
        ferryx_hub::goals::TurnOrigin::HumanCorrection,
        None,
        None,
    )
    .await?;
    Ok(true)
}

/// A person typed raw keys into `session_id`. When the pane belongs to a lane, the hub records
/// one human_correction turn per typing burst. The keys themselves are never stored.
pub(crate) fn note_lane_keystrokes(session_id: &str, now_ms: u64) {
    if drop_observation_on_standby(
        "keystrokes",
        || json!({ "kind": "keystrokes", "sessionId": session_id, "nowMs": now_ms }),
    ) {
        return;
    }
    let Some((hub, _)) = supervisor_view() else {
        return;
    };
    if tokio::runtime::Handle::try_current().is_err() {
        return;
    }
    let pool = hub.pool.clone();
    let session_id = session_id.to_owned();
    ferryx_hub::running_bot::spawn(ferryx_foundation::task::boxed(async move {
        if let Err(error) =
            record_human_keystrokes(&pool, &KEYSTROKE_BURSTS, &session_id, now_ms).await
        {
            tracing::warn!(%error, session_id = %session_id, "a human typing turn was not recorded");
        }
    }));
}

/// The pane, request id and raw words of a send or answer; `None` for any other op.
pub(super) fn control_turn(op: &AgentControlOp) -> Option<(&str, Option<&str>, String)> {
    let (session_id, request_id) = match op {
        AgentControlOp::Send {
            session_id,
            request_id,
            ..
        }
        | AgentControlOp::Answer {
            session_id,
            request_id,
            ..
        } => (session_id.as_str(), request_id.as_deref()),
        _ => return None,
    };
    // The raw words: `turns::excerpt` redacts secrets before it caps the length. The audit
    // line is already cut, so a secret straddling its cut would slip past redaction.
    let text = match op {
        AgentControlOp::Send { text, .. } => text.clone(),
        AgentControlOp::Answer { answer, .. } => match &answer.custom_text {
            Some(text) => text.clone(),
            None => crate::agent_control::policy::audit_text(op).unwrap_or_default(),
        },
        _ => String::new(),
    };
    Some((session_id, request_id, text))
}

/// The turn an accepted agent-control send drove on a lane's pane: a person's relayed words
/// (chat, lane-thread reply, Slack approval) as human_correction, a `hub-goal-*` supervisor
/// send as supervisor_proposal. Other request ids record nothing.
pub(super) async fn record_control_turn(
    pool: &ferryx_hub::goals::SqlitePool,
    op: &AgentControlOp,
) -> Result<bool, HubError> {
    let Some((session_id, request_id, text)) = control_turn(op) else {
        return Ok(false);
    };
    Ok(
        ferryx_hub::goals::turns::record_send_turn(pool, session_id, request_id, &text)
            .await?
            .is_some(),
    )
}

/// [`record_control_turn`] for a standby's pane: the lane of `session_id` on the paired host
/// `host_id`.
pub(super) async fn record_forwarded_control_turn(
    pool: &ferryx_hub::goals::SqlitePool,
    host_id: &str,
    op: &AgentControlOp,
) -> Result<bool, HubError> {
    let Some((session_id, request_id, text)) = control_turn(op) else {
        return Ok(false);
    };
    let Some(origin) = ferryx_hub::goals::turns::origin_for_request_id(request_id) else {
        return Ok(false);
    };
    let Some(lane_key) = lane_of_host_session(pool, host_id, session_id).await? else {
        return Ok(false);
    };
    ferryx_hub::goals::turns::record_turn(pool, &lane_key, origin, Some(&text), None).await?;
    Ok(true)
}

/// Called after an agent-control mutation succeeded. Records the lane turn it drove, if any.
pub(crate) fn note_agent_control_input(op: &AgentControlOp) {
    let request_id = op.mutation_request_id();
    if ferryx_hub::goals::turns::origin_for_request_id(request_id.as_deref()).is_none() {
        return;
    }
    // The goal loop (`hub-goal-*`) and the supervisor dispatcher (`sv-*`) record their own
    // turn once the pane is seen starting it.
    if ferryx_hub::goals::turns::records_own_turn(request_id.as_deref()) {
        return;
    }
    if drop_observation_on_standby(
        "agent control input",
        || json!({ "kind": "agentControlInput", "op": op }),
    ) {
        return;
    }
    let Some((hub, _)) = supervisor_view() else {
        return;
    };
    if tokio::runtime::Handle::try_current().is_err() {
        return;
    }
    let pool = hub.pool.clone();
    let op = op.clone();
    ferryx_hub::running_bot::spawn(ferryx_foundation::task::boxed(async move {
        if let Err(error) = record_control_turn(&pool, &op).await {
            tracing::warn!(%error, "a lane turn was not recorded");
        }
    }));
}

/// Settles the supervisor PTY run bound to a local pane from an idle reading of it. Noted in
/// `idle` first: a run whose start commits after this reading finds it there.
pub(super) fn settle_pty_run(
    pool: &ferryx_hub::goals::SqlitePool,
    supervisor: &Arc<ferryx_hub::supervisor::SupervisorRuntime>,
    idle: &ferryx_hub::supervisor::receipts::IdleLedger,
    instance: &str,
    observation: &crate::agent_control::events::AgentObservation,
) {
    idle.note_idle(&observation.session_id, instance, observation.sequence);
    let pool = pool.clone();
    let supervisor = Arc::clone(supervisor);
    let session_id = observation.session_id.clone();
    let instance = instance.to_owned();
    let sequence = observation.sequence;
    ferryx_hub::running_bot::spawn(ferryx_foundation::task::boxed(async move {
        use ferryx_hub::supervisor::receipts::{record_pty_settle_across_restart, PtySettle};
        // A run that started under an earlier daemon is ended by an idle reading of this one.
        match record_pty_settle_across_restart(
            &pool,
            &supervisor,
            ferryx_hub::agent_control::LOCAL_HOST_ID,
            &session_id,
            &instance,
            sequence,
        )
        .await
        {
            Ok(PtySettle::Settled(dispatch))
                if !dispatch
                    .run_id
                    .as_deref()
                    .is_some_and(|run| run.contains(&format!(":{instance}:"))) =>
            {
                tracing::info!(request_id = %dispatch.request_id, "a supervisor run started under an earlier daemon was settled by this daemon's idle reading");
            }
            Ok(_) => {}
            Err(error) => {
                tracing::warn!(%error, session_id = %session_id, "a supervisor run settle was not recorded");
            }
        }
    }));
}

/// How long a hub generation's startup conversion waits for legacy turns still running in their
/// panes before it marks them `uncertain` ([`ferryx_hub::supervisor::cutover::convert_at_startup`]).
pub(super) const LEGACY_TURN_DRAIN: std::time::Duration = std::time::Duration::from_secs(10 * 60);

pub(super) fn settles_of(
    worked: &mut std::collections::HashSet<String>,
    observation: &crate::agent_control::events::AgentObservation,
) -> Settles {
    let idle =
        matches!(observation.state, AgentControlState::Idle) && observation.prompt_id.is_none();
    if matches!(
        observation.state,
        AgentControlState::Working | AgentControlState::Blocked
    ) {
        worked.insert(observation.session_id.clone());
    }
    Settles {
        pty_run: idle,
        legacy_turn: idle && worked.remove(&observation.session_id),
    }
}

/// Clears the legacy turn of a pane that settled and wakes a waiting startup conversion. Once
/// the generation's conversion finished no legacy turn can be running (it waited for each one
/// or marked it `uncertain`, and nothing sends a new one), so `converted` skips the write.
pub(super) fn settle_legacy_turn(
    pool: &ferryx_hub::goals::SqlitePool,
    converted: &tokio::sync::watch::Receiver<bool>,
    session_id: String,
) {
    if *converted.borrow() {
        return;
    }
    let pool = pool.clone();
    ferryx_hub::running_bot::spawn(ferryx_foundation::task::boxed(async move {
        if let Err(error) =
            ferryx_hub::supervisor::cutover::settle_legacy_turn(&pool, &session_id).await
        {
            tracing::warn!(%error, session_id = %session_id, "a settled legacy turn was not cleared");
        }
    }));
}

/// The settles of the latest reading of every pane: at generation start (readings published
/// while no generation listened) and after the observer lagged (readings it dropped). A pane
/// working or blocked now is remembered in `worked`, so its next idle reading ends its turn. A
/// pane idle now, without a pending prompt, settles its supervisor run (`settle_run`) and
/// whatever legacy turn was sent to it: no code sends a legacy turn any more, so an idle pane's
/// legacy turn has ended, whether it ended before this generation or while readings were lost.
/// The legacy clears are awaited, so a waiting startup conversion sees them before it rereads.
pub(super) async fn sweep_latest(
    pool: &ferryx_hub::goals::SqlitePool,
    worked: &mut std::collections::HashSet<String>,
    converted: &tokio::sync::watch::Receiver<bool>,
    readings: impl IntoIterator<Item = crate::agent_control::events::AgentObservation>,
    mut settle_run: impl FnMut(&crate::agent_control::events::AgentObservation),
) {
    for latest in readings {
        if matches!(
            latest.state,
            AgentControlState::Working | AgentControlState::Blocked
        ) {
            worked.insert(latest.session_id.clone());
            continue;
        }
        if !matches!(latest.state, AgentControlState::Idle) || latest.prompt_id.is_some() {
            continue;
        }
        worked.remove(&latest.session_id);
        settle_run(&latest);
        if *converted.borrow() {
            continue;
        }
        if let Err(error) =
            ferryx_hub::supervisor::cutover::settle_legacy_turn(pool, &latest.session_id).await
        {
            tracing::warn!(%error, session_id = %latest.session_id, "a settled legacy turn was not cleared");
        }
    }
}

/// Sequence of the first observation in this session's current state run. A blocked pane
/// re-observed while its screen redraws is the same run, so its notice keeps one dedupe key;
/// each new run (a new turn, a new block) gets a new key.
pub(super) fn state_run(
    runs: &mut std::collections::HashMap<String, (AgentControlState, Option<String>, u64)>,
    observation: &crate::agent_control::events::AgentObservation,
) -> u64 {
    let current = (
        observation.state,
        observation.prompt_id.clone(),
        observation.sequence,
    );
    let entry = runs
        .entry(observation.session_id.clone())
        .or_insert_with(|| current.clone());
    if entry.0 != current.0 || entry.1 != current.1 {
        *entry = current;
    }
    entry.2
}

/// The pending prompt of an `agents.read` result as a card the owner notice can carry.
pub(super) fn approval_card(
    session_id: &str,
    read: &Value,
) -> Option<ferryx_hub::sessions::watch::ApprovalCard> {
    let pending = read.pointer("/session/pending")?;
    let prompt_id = pending.get("id").and_then(Value::as_str)?.to_owned();
    let screen_revision = read
        .pointer("/session/screenRevision")
        .and_then(Value::as_str)?
        .to_owned();
    let options: Vec<String> = pending
        .get("options")
        .and_then(Value::as_array)?
        .iter()
        .map(|option| {
            option
                .get("label")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned()
        })
        .collect();
    (!options.is_empty() && pending.get("multiSelect").and_then(Value::as_bool) != Some(true)).then(
        || ferryx_hub::sessions::watch::ApprovalCard {
            session_id: session_id.to_owned(),
            prompt_id,
            screen_revision,
            options,
        },
    )
}

pub(super) fn last_screen_context(text: &str) -> Option<String> {
    let mut lines = text
        .lines()
        .rev()
        .filter_map(|line| {
            let line = line.split_whitespace().collect::<Vec<_>>().join(" ");
            (!line.is_empty()).then_some(line)
        })
        .take(3)
        .collect::<Vec<_>>();
    if lines.is_empty() {
        return None;
    }
    lines.reverse();
    let joined = lines.join(" / ");
    Some(joined.chars().take(200).collect())
}

/// Turns one pane observation into owner notices. The hub never types into the pane here: a
/// question or approval waits for the owner, who answers from the notice card or the terminal.
pub(super) async fn on_agent_event(
    hub: &Arc<Hub>,
    control: &DaemonBridge,
    agents: &mut std::collections::HashMap<String, String>,
    omo_polled: bool,
    run: u64,
    observation: crate::agent_control::events::AgentObservation,
) -> Result<(), HubError> {
    let session_id = observation.session_id.clone();
    let mut question = None;
    let mut blocked_context = None;
    let mut approval = None;
    let mut name = None;
    let wants_owner =
        observation.prompt_id.is_some() || matches!(observation.state, AgentControlState::Blocked);
    if wants_owner {
        if let Ok(value) = control
            .execute(
                None,
                AgentOp::Read {
                    session_id: session_id.clone(),
                },
            )
            .await
        {
            if let Some(agent) = value.pointer("/session/agent").and_then(Value::as_str) {
                agents.insert(session_id.clone(), agent.to_owned());
            }
            name = value
                .pointer("/session/cwd")
                .and_then(Value::as_str)
                .and_then(|cwd| std::path::Path::new(cwd).file_name())
                .map(|base| base.to_string_lossy().into_owned());
            let pending_question = value
                .pointer("/session/pending/question")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|text| !text.is_empty())
                .map(str::to_owned)
                .or_else(|| {
                    value
                        .pointer("/session/pending/title")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|text| !text.is_empty())
                        .map(str::to_owned)
                });
            let reason = value
                .pointer("/session/reason")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|text| !text.is_empty())
                .map(str::to_owned);
            question = pending_question.or(reason);
            approval = approval_card(&session_id, &value);
            // A blocked pane with no structured prompt still has the text it waits on: the
            // last screen lines are what the owner has to answer. It rides along as context
            // rather than as the question, so the notice keeps its stable dedupe key.
            if question.is_none() {
                blocked_context = value
                    .pointer("/session/screen/text")
                    .and_then(Value::as_str)
                    .and_then(last_screen_context);
            }
        }
    }
    if omo_polled && agents.get(&session_id).map(String::as_str) == Some("omo") {
        return Ok(());
    }
    let target = format!("local:{session_id}");
    let watched = ferryx_hub::sessions::watch::Watcher::is_watched(&hub.pool, &target).await?;
    let shown = ferryx_hub::sessions::watch::short_id(&session_id).to_owned();
    let blocked = matches!(observation.state, AgentControlState::Blocked);
    let obs = Observation {
        target: target.clone(),
        machine: "local".into(),
        session_id: session_id.clone(),
        name: name.map_or(shown.clone(), |base| format!("{base} {shown}")),
        message_count: run,
        streaming: matches!(observation.state, AgentControlState::Working),
        blocking_question: blocked && question.is_none(),
        question,
        last_assistant: blocked_context.unwrap_or_default(),
        watched,
        machine_failed: false,
        failed: observation.kind.as_deref().is_some_and(|kind| {
            let kind = kind.to_ascii_lowercase();
            kind.contains("fail") || kind.contains("error") || kind.contains("crash")
        }),
        approval,
    };
    hub.ingest(&obs).await?;
    Ok(())
}
