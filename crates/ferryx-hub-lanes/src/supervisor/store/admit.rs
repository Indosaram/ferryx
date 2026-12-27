use super::*;

/// `lanes.done_signals` of an admitted lane: the typed checks of its contract's requirements,
/// as a JSON array of [`crate::lanes::signals::DoneSignal`]. The settlement re-reads the live
/// contract (an owner correction can change it); this column shows what was admitted. A
/// requirement whose verifier is not a typed check (an older or owner-typed prose verifier)
/// contributes nothing: there is nothing Ferryx can run for it.
pub fn lane_done_signals(requirements: &[RequirementSpec]) -> String {
    let checks: Vec<crate::lanes::signals::DoneSignal> = requirements
        .iter()
        .filter_map(|requirement| crate::goals::evidence::verifier_signal(&requirement.verifier))
        .collect();
    serde_json::to_string(&checks).unwrap_or_else(|_| "[]".to_owned())
}

pub async fn admitted_request(
    conn: &mut SqliteConnection,
    source_adapter: ChannelProvider,
    source_message_id: &str,
) -> Result<Option<Admitted>, SupervisorError> {
    type AdmittedRow = (String, String, String, String, String, i64, i64, String);
    let row: Option<AdmittedRow> = sqlx::query_as(
        "SELECT r.supervisor_id, r.owner_principal, r.body_sha256, r.goal_id, g.lane_key,
                r.admitted_revision, g.revision, r.created_at
         FROM supervisor_requests r JOIN supervisor_goals g ON g.goal_id = r.goal_id
         WHERE r.source_adapter = ? AND r.source_message_id = ?",
    )
    .bind(source_adapter.as_str())
    .bind(source_message_id)
    .fetch_optional(&mut *conn)
    .await?;
    Ok(row.map(
        |(
            supervisor_id,
            owner_principal,
            body_sha256,
            goal_id,
            lane_key,
            admitted_revision,
            current_revision,
            admitted_at,
        )| Admitted {
            receipt: AdmissionReceipt {
                supervisor_id: supervisor_id.clone(),
                dispatch_request_id: dispatch_request_id(&goal_id, admitted_revision, 1),
                goal_id,
                lane_key,
                source_adapter,
                source_message_id: source_message_id.to_owned(),
                revision: admitted_revision,
                admitted_at,
            },
            supervisor_id,
            owner_principal,
            body_sha256,
            current_revision,
        },
    ))
}

/// The adapter of an earlier admission of an `adopt:<lane>` message id, from any adapter.
pub async fn adoption_adapter(
    conn: &mut SqliteConnection,
    source_message_id: &str,
) -> Result<Option<ChannelProvider>, SupervisorError> {
    let adapter: Option<String> = sqlx::query_scalar(
        "SELECT source_adapter FROM supervisor_requests WHERE source_message_id = ? LIMIT 1",
    )
    .bind(source_message_id)
    .fetch_optional(&mut *conn)
    .await?;
    adapter
        .map(|adapter| adapter.parse::<ChannelProvider>())
        .transpose()
}

/// The receipt of an earlier admission, if it is a replay of the same request: the same
/// supervisor and owner (`CROSS_OWNER` otherwise) and the same body (`REQUEST_CONFLICT`
/// otherwise).
pub fn replayed_receipt(
    admitted: Admitted,
    supervisor_id: &str,
    owner_principal: &str,
    source_adapter: ChannelProvider,
    source_message_id: &str,
    body_sha256: &str,
) -> Result<AdmissionReceipt, SupervisorError> {
    if admitted.supervisor_id != supervisor_id || admitted.owner_principal != owner_principal {
        return Err(SupervisorError::CrossOwner(format!(
            "{source_adapter} message {source_message_id}"
        )));
    }
    if admitted.body_sha256 != body_sha256 {
        return Err(SupervisorError::RequestBodyChanged {
            source_adapter,
            source_message_id: source_message_id.to_owned(),
            goal_id: admitted.receipt.goal_id,
            revision: admitted.current_revision,
        });
    }
    Ok(admitted.receipt)
}

/// The receipt of an earlier admission of this source message, checked exactly like
/// [`admit_request`]'s replay (owner, then body hash), or `None` when the message was never
/// admitted. Admission handlers call it before resolving a scope, so a same-body replay always
/// returns the existing goal whatever the current projects and hosts are.
pub async fn replayed_admission(
    pool: &SqlitePool,
    supervisor_id: &str,
    owner_principal: &str,
    source_adapter: ChannelProvider,
    source_message_id: &str,
    body: &str,
) -> Result<Option<AdmissionReceipt>, SupervisorError> {
    let mut conn = pool.acquire().await?;
    let Some(admitted) = admitted_request(&mut conn, source_adapter, source_message_id).await?
    else {
        return Ok(None);
    };
    replayed_receipt(
        admitted,
        supervisor_id,
        owner_principal,
        source_adapter,
        source_message_id,
        &sha256_hex(body),
    )
    .map(Some)
}

/// Status, attached pane, legacy proposal state and legacy goal mode of a legacy lane.
pub type LegacyLaneRow = (String, Option<String>, Option<String>, Option<String>);

/// Refuses a legacy lane that cannot be adopted at `admitted_mode` now. `LEGACY_LANE_LIVE`: a
/// worker attached to a lane that has not ended, a legacy goal turn `pending` or `sent` (left
/// from before the legacy loop was removed), or a lane close removing its worktree.
/// `LEGACY_TERMS_CHANGED`: a legacy goal that became stricter after the adoption read it (now
/// `off`, or `supervised` under a `full` adoption). `NOT_FOUND` for an unknown lane.
///
/// Runs under the admission's write lock. No code commits a new legacy turn: a `sent` turn ends
/// when its pane settles ([`cutover::settle_legacy_turn`]) and the startup conversion marks a
/// `pending` one `uncertain`. A lane close claims each worktree `removing` in a statement
/// that refuses an adopted lane, so of a racing adoption and a close exactly one wins.
///
/// The adopted requirements and budget are re-checked by the caller against
/// [`AdmitTerms::legacy_goal_read`].
pub async fn legacy_lane_live(
    conn: &mut SqliteConnection,
    lane_key: &str,
    admitted_mode: GoalMode,
) -> Result<(), SupervisorError> {
    let row: Option<LegacyLaneRow> = sqlx::query_as(
        "SELECT l.status, l.omo_thread_id, g.proposal_state, g.mode
         FROM lanes l LEFT JOIN lane_goal g ON g.lane_key = l.key WHERE l.key = ?",
    )
    .bind(lane_key)
    .fetch_optional(&mut *conn)
    .await?;
    let Some((status, pane, proposal_state, legacy_mode)) = row else {
        return Err(SupervisorError::NotFound {
            kind: "lane",
            id: lane_key.to_owned(),
        });
    };
    let stricter = match legacy_mode.as_deref() {
        Some(mode) if mode == GoalMode::Off.as_str() => true,
        Some(mode) if mode == GoalMode::Supervised.as_str() => admitted_mode == GoalMode::Full,
        _ => false,
    };
    if stricter {
        let mode = legacy_mode.unwrap_or_default();
        return Err(SupervisorError::LegacyTermsChanged {
            lane_key: lane_key.to_owned(),
            why: format!(
                "its legacy goal changed to {mode}; adopt it again to take its current terms"
            ),
        });
    }
    let ended = matches!(status.as_str(), "verified_done" | "closed" | "failed");
    let attached = !ended && pane.as_deref().is_some_and(|pane| !pane.is_empty());
    let turn_in_flight = [ProposalState::Pending, ProposalState::Sent]
        .iter()
        .any(|state| proposal_state.as_deref() == Some(state.as_str()));
    let closing: Option<String> = sqlx::query_scalar(
        "SELECT path FROM lane_owned_worktrees WHERE lane_key = ? AND state = 'removing' LIMIT 1",
    )
    .bind(lane_key)
    .fetch_optional(&mut *conn)
    .await?;
    if !attached && !turn_in_flight && closing.is_none() {
        return Ok(());
    }
    let mut why = status;
    if attached {
        why.push_str(", worker attached");
    }
    if turn_in_flight {
        why.push_str(", legacy turn in flight");
    }
    if let Some(path) = closing {
        why.push_str(&format!(", worktree {path} being removed by a lane close"));
    }
    why.push_str(
        "; end it, let its legacy turn settle and let a close finish or fail before adopting it",
    );
    Err(SupervisorError::LegacyLaneLive {
        lane_key: lane_key.to_owned(),
        why,
    })
}

/// Admits one owner request in a single write transaction: the lane, its goal contract, the
/// supervisor goal (`ready`), the typed execution binding, the request dedupe row and the
/// initial ready dispatch intent. Nothing is visible until commit; a failure leaves none of
/// them. Acknowledge the owner only from the returned receipt.
///
/// A replay of the same source message with the same body returns the original receipt and
/// writes nothing. A changed body is [`SupervisorError::RequestBodyChanged`], never a second
/// launch.
pub async fn admit_request(
    pool: &SqlitePool,
    rt: &SupervisorRuntime,
    request: &AdmitRequest,
) -> Result<Admission, SupervisorError> {
    admit_request_with(pool, rt, request, &AdmitTerms::default()).await
}

/// [`admit_request`] with [`AdmitTerms`] checked and applied in the same transaction: an
/// owner hold commits the goal as `awaiting_owner`, and an adoption re-checks its legacy lane
/// before anything is written. A replay returns the original receipt before either applies;
/// for an adoption, an `adopt:<lane>` admission from any adapter is that replay.
pub async fn admit_request_with(
    pool: &SqlitePool,
    rt: &SupervisorRuntime,
    request: &AdmitRequest,
    terms: &AdmitTerms,
) -> Result<Admission, SupervisorError> {
    admit_request_bound(pool, rt, request, terms, None).await
}

/// [`admit_request_with`] that also binds an existing pane the owner chose (`session`) to
/// the new goal's first generation, in the same transaction: `provider_session_id` is set
/// before any dispatcher can read the binding, so the goal is delivered to that pane (on a
/// paired host, through the paired path) and no pane is launched for it.
///
/// The session's host must be the goal's target host and the worker a pane (checked first,
/// before anything is read). A session another open goal (not completed or cancelled) is
/// bound to on that host is refused with [`SupervisorError::SessionAlreadyBound`]; that check
/// runs after the replay lookup, so a replay of an admitted request returns its original
/// receipt (and binding) even when its pane is now held.
pub async fn admit_request_bound(
    pool: &SqlitePool,
    rt: &SupervisorRuntime,
    request: &AdmitRequest,
    terms: &AdmitTerms,
    session: Option<&BoundSession>,
) -> Result<Admission, SupervisorError> {
    request.validate()?;
    if let Some(session) = session {
        require_id("provider session id", &session.session_id, MAX_ID_CHARS)?;
        if session.host_id != request.target.host_id {
            return Err(SupervisorError::Invalid(format!(
                "session {} is on host {}, but the goal targets host {}",
                session.session_id, session.host_id, request.target.host_id
            )));
        }
        if request.target.kind != ExecutionKind::Pty {
            return Err(SupervisorError::Invalid(
                "only a terminal (pty) worker can be bound to an existing pane".into(),
            ));
        }
    }
    match &terms.adopts_lane {
        Some(lane) if request.source_message_id != format!("{ADOPT_MESSAGE_PREFIX}{lane}") => {
            return Err(SupervisorError::Invalid(format!(
                "an adoption of lane {lane} must use source message id {ADOPT_MESSAGE_PREFIX}{lane}"
            )))
        }
        None if request.source_message_id.starts_with(ADOPT_MESSAGE_PREFIX) => {
            return Err(SupervisorError::Invalid(format!(
                "source message ids starting with {ADOPT_MESSAGE_PREFIX} are reserved for adoption"
            )))
        }
        Some(lane) if terms.legacy_goal_read.is_none() => {
            return Err(SupervisorError::Invalid(format!(
                "an adoption of lane {lane} must carry the legacy goal it read"
            )))
        }
        _ => {}
    }
    if let Some(detail) = &terms.owner_hold {
        require_text("owner hold detail", detail, MAX_BODY_CHARS)?;
    }
    if terms.observed && session.is_none() {
        return Err(SupervisorError::Invalid(
            "a handed-over goal needs the session it observes".into(),
        ));
    }
    let mut tx = pool.begin_write().await?;
    let admission = admit_in_tx(&mut tx, request, terms, session).await?;
    if admission.duplicate {
        return Ok(admission);
    }
    tx.commit().await?;
    let goal_id = &admission.receipt.goal_id;
    rt.changes().announce(goal_id);
    if terms.owner_hold.is_some() {
        // A goal admitted already held is a settle the owner must hear about, where he asked.
        after_settle(pool, rt, goal_id, RunState::AwaitingOwner).await;
    }
    Ok(admission)
}

/// The stored source message id under which work item `item` of `message_id` was admitted.
pub async fn work_item_request(
    conn: &mut SqliteConnection,
    source_adapter: ChannelProvider,
    message_id: &str,
    item: &str,
) -> Result<Option<String>, SupervisorError> {
    Ok(
        sqlx::query_scalar("SELECT value FROM hub_meta WHERE key = ?")
            .bind(work_item_key(source_adapter, message_id, item))
            .fetch_optional(&mut *conn)
            .await?,
    )
}

fn work_item_key(source_adapter: ChannelProvider, message_id: &str, item: &str) -> String {
    format!(
        "supervisor_work_item:{}:{message_id}#{item}",
        source_adapter.as_str()
    )
}

/// Checks and writes one admission inside the caller's write transaction. A replay writes
/// nothing and is marked `duplicate`. The caller commits, then announces.
pub async fn admit_in_tx(
    tx: &mut sqlx::Transaction<'static, sqlx::Sqlite>,
    request: &AdmitRequest,
    terms: &AdmitTerms,
    session: Option<&BoundSession>,
) -> Result<Admission, SupervisorError> {
    let body_sha256 = sha256_hex(&request.body);
    let operation_grant = grant_json(request)?;
    // A lane is adopted once, whichever adapter asks: the dedupe key is (adapter, message id),
    // so under the write lock an adoption first looks for `adopt:<lane>` from any adapter and
    // replays that admission (same owner and body) or refuses, never admitting a second goal.
    let adopts_once =
        terms.adopts_lane.is_some() || request.source_message_id.starts_with(ADOPT_SESSION_PREFIX);
    let replay_adapter = if adopts_once {
        adoption_adapter(tx, &request.source_message_id)
            .await?
            .unwrap_or(request.source_adapter)
    } else {
        request.source_adapter
    };
    // Several work items of one message are separate requests: the first keeps the message id,
    // every further one gets `<message id>#<item>`. Decided under the write lock.
    let mut source_message_id = request.source_message_id.clone();
    if let Some(item) = &terms.work_item {
        let known = work_item_request(tx, replay_adapter, &request.source_message_id, item).await?;
        if let Some(known) = known {
            source_message_id = known;
        } else if let Some(first) =
            admitted_request(tx, replay_adapter, &request.source_message_id).await?
        {
            // The message's body never changes between its work items.
            replayed_receipt(
                first,
                &request.supervisor_id,
                &request.owner_principal,
                replay_adapter,
                &request.source_message_id,
                &body_sha256,
            )?;
            source_message_id = format!(
                "{}#{}",
                request.source_message_id,
                item.get(..16).unwrap_or(item)
            );
        }
    }
    if let Some(admitted) = admitted_request(tx, replay_adapter, &source_message_id).await? {
        return Ok(Admission {
            receipt: replayed_receipt(
                admitted,
                &request.supervisor_id,
                &request.owner_principal,
                replay_adapter,
                &source_message_id,
                &body_sha256,
            )?,
            duplicate: true,
        });
    }
    if let Some(question_id) = &terms.answers {
        require_answered_by(
            tx,
            question_id,
            &source_id(
                request.source_adapter,
                &request.source_message_id,
            ),
        )
        .await?;
    }

    let owner = owner_of_supervisor(tx, &request.supervisor_id).await?;
    if owner != request.owner_principal {
        return Err(SupervisorError::CrossOwner(format!(
            "supervisor {}",
            request.supervisor_id
        )));
    }
    require_project_of(tx, &request.supervisor_id, &request.project_id).await?;
    let mapped: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM supervisor_project_hosts WHERE project_id = ? AND host_id = ?)",
    )
    .bind(&request.project_id)
    .bind(&request.target.host_id)
    .fetch_one(&mut **tx)
    .await?;
    if !mapped {
        return Err(SupervisorError::NotFound {
            kind: "project host mapping",
            id: format!("{}@{}", request.project_id, request.target.host_id),
        });
    }
    if let Some(binding_id) = &request.channel_binding_id {
        let binding: Option<(String, String)> = sqlx::query_as(
            "SELECT supervisor_id, owner_principal FROM supervisor_channel_bindings
             WHERE binding_id = ?",
        )
        .bind(binding_id)
        .fetch_optional(&mut **tx)
        .await?;
        match binding {
            None => {
                return Err(SupervisorError::NotFound {
                    kind: "channel binding",
                    id: binding_id.clone(),
                })
            }
            Some((supervisor_id, owner_principal))
                if supervisor_id != request.supervisor_id
                    || owner_principal != request.owner_principal =>
            {
                return Err(SupervisorError::CrossOwner(format!(
                    "channel binding {binding_id}"
                )))
            }
            Some(_) => {}
        }
    }
    if let Some(session) = session {
        // Under the write lock: of two admissions choosing the same pane exactly one commits.
        let holder: Option<String> = sqlx::query_scalar(
            "SELECT b.goal_id FROM supervisor_execution_bindings b
               JOIN supervisor_goals g ON g.goal_id = b.goal_id
              WHERE b.kind = 'pty' AND b.host_id = ? AND b.provider_session_id = ?
                AND g.run_state NOT IN ('completed','cancelled')
              LIMIT 1",
        )
        .bind(&session.host_id)
        .bind(&session.session_id)
        .fetch_optional(&mut **tx)
        .await?;
        if let Some(goal_id) = holder {
            return Err(SupervisorError::SessionAlreadyBound {
                host_id: session.host_id.clone(),
                session_id: session.session_id.clone(),
                goal_id,
            });
        }
    }
    // Checked under the write lock. A legacy launch attaches its pane only through
    // [`attach_legacy_pane`], which refuses a lane this admission adopted, so SQLite's write
    // serialization lets exactly one of the two commit.
    if let Some(legacy) = &terms.adopts_lane {
        legacy_lane_live(tx, legacy, request.mode).await?;
        if let Some(read) = terms.legacy_goal_read {
            let now: Option<(i64, i64)> =
                sqlx::query_as("SELECT revision, turns_used FROM lane_goal WHERE lane_key = ?")
                    .bind(legacy)
                    .fetch_optional(&mut **tx)
                    .await?;
            if now != read.map(|(revision, used)| (revision, i64::from(used))) {
                return Err(SupervisorError::LegacyTermsChanged {
                    lane_key: legacy.clone(),
                    why: "its legacy goal's requirements, turn limit or turns used changed; adopt it again to take its current terms".into(),
                });
            }
        }
    }

    let goal_uuid = terms.goal_id.unwrap_or_else(Uuid::new_v4);
    let goal_id = goal_uuid.to_string();
    let lane_key = lane_key_for(&goal_uuid);
    let now = now_rfc3339();
    let provider_session_id = session.map(|session| session.session_id.as_str());
    let dispatch = insert_goal(
        tx,
        request,
        &goal_id,
        &lane_key,
        &operation_grant,
        provider_session_id,
        &now,
    )
    .await?;
    sqlx::query(
        "INSERT INTO supervisor_requests(source_adapter, source_message_id, body, body_sha256,
                supervisor_id, goal_id, owner_principal, channel_binding_id, admitted_revision,
                created_at)
         VALUES(?,?,?,?,?,?,?,?,1,?)",
    )
    .bind(request.source_adapter.as_str())
    .bind(&source_message_id)
    .bind(&request.body)
    .bind(&body_sha256)
    .bind(&request.supervisor_id)
    .bind(&goal_id)
    .bind(&request.owner_principal)
    .bind(request.channel_binding_id.as_deref())
    .bind(&now)
    .execute(&mut **tx)
    .await?;
    if let Some(item) = &terms.work_item {
        sqlx::query("INSERT INTO hub_meta(key, value) VALUES(?, ?)")
            .bind(work_item_key(
                request.source_adapter,
                &request.source_message_id,
                item,
            ))
            .bind(&source_message_id)
            .execute(&mut **tx)
            .await?;
    }
    if let Some(detail) = &terms.owner_hold {
        // The same end state as an owner hold right after admission, without the window.
        sqlx::query(
            "UPDATE supervisor_goals SET run_state = ?, state_detail = ?, revision = 2, updated_at = ?
             WHERE goal_id = ?",
        )
        .bind(RunState::AwaitingOwner.as_str())
        .bind(detail)
        .bind(&now)
        .bind(&goal_id)
        .execute(&mut **tx)
        .await?;
        sqlx::query(
            "UPDATE supervisor_dispatches SET state = 'superseded', updated_at = ?
             WHERE goal_id = ? AND state = 'ready'",
        )
        .bind(&now)
        .bind(&goal_id)
        .execute(&mut **tx)
        .await?;
    }
    if terms.observed {
        // A handed-over session already runs: the goal is running and nothing is ever typed
        // into its pane. Its lane is working in the same transaction, so lane oversight (the
        // reminders, stall and stuck alerts and ceilings) covers it like a dispatched lane.
        sqlx::query(
            "UPDATE supervisor_goals SET run_state = ?, revision = 2, updated_at = ?
             WHERE goal_id = ?",
        )
        .bind(RunState::Running.as_str())
        .bind(&now)
        .bind(&goal_id)
        .execute(&mut **tx)
        .await?;
        crate::lanes::state::project_working_in(tx, &lane_key, "handed over")
            .await
            .map_err(|error| SupervisorError::Invalid(error.to_string()))?;
        sqlx::query(
            "UPDATE supervisor_dispatches SET state = 'superseded', updated_at = ?
             WHERE goal_id = ? AND state = 'ready'",
        )
        .bind(&now)
        .bind(&goal_id)
        .execute(&mut **tx)
        .await?;
    }
    Ok(Admission {
        receipt: AdmissionReceipt {
            supervisor_id: request.supervisor_id.clone(),
            goal_id,
            lane_key,
            source_adapter: request.source_adapter,
            source_message_id,
            revision: 1,
            dispatch_request_id: dispatch.request_id,
            admitted_at: now,
        },
        duplicate: false,
    })
}

pub fn grant_json(request: &AdmitRequest) -> Result<String, SupervisorError> {
    serde_json::to_string(&request.operation_grant)
        .map_err(|error| SupervisorError::Invalid(format!("operation grant: {error}")))
}

/// The rows of one new goal at revision 1, `ready`, with its first intent: the lane, its
/// contract, the supervisor goal and the execution binding.
pub async fn insert_goal(
    conn: &mut SqliteConnection,
    request: &AdmitRequest,
    goal_id: &str,
    lane_key: &str,
    operation_grant: &str,
    provider_session_id: Option<&str>,
    now: &str,
) -> Result<Dispatch, SupervisorError> {
    let lead = format!("supervisor:{}", request.supervisor_id);
    sqlx::query(
        "INSERT INTO lanes(key, title, lead_session_key, cwd, session_key, status, done_signals,
                last_activity_at)
         VALUES(?,?,?,?,?,'queued',?,?)",
    )
    .bind(lane_key)
    .bind(&request.title)
    .bind(&lead)
    .bind(&request.cwd)
    .bind(&lead)
    .bind(lane_done_signals(&request.requirements))
    .bind(now)
    .execute(&mut *conn)
    .await?;
    sqlx::query("INSERT INTO lane_goal(lane_key, mode, turn_limit, updated_at) VALUES(?,?,?,?)")
        .bind(lane_key)
        .bind(request.mode.as_str())
        .bind(i64::from(request.turn_limit))
        .bind(now)
        .execute(&mut *conn)
        .await?;
    for requirement in &request.requirements {
        sqlx::query(
            "INSERT INTO lane_goal_requirements(lane_key, req_id, text, verifier, status,
                    evidence_json, updated_at)
             VALUES(?,?,?,?,'pending','[]',?)",
        )
        .bind(lane_key)
        .bind(requirement.id.trim())
        .bind(&requirement.text)
        .bind(&requirement.verifier)
        .bind(now)
        .execute(&mut *conn)
        .await?;
    }
    sqlx::query(
        "INSERT INTO supervisor_goals(goal_id, supervisor_id, project_id, lane_key,
                owner_principal, run_state, revision, operation_grant, created_at, updated_at)
         VALUES(?,?,?,?,?,?,1,?,?,?)",
    )
    .bind(goal_id)
    .bind(&request.supervisor_id)
    .bind(&request.project_id)
    .bind(lane_key)
    .bind(&request.owner_principal)
    .bind(RunState::Ready.as_str())
    .bind(operation_grant)
    .bind(now)
    .bind(now)
    .execute(&mut *conn)
    .await?;
    sqlx::query(
        "INSERT INTO supervisor_execution_bindings(goal_id, kind, host_id, provider_session_id,
                generation, updated_at)
         VALUES(?,?,?,?,1,?)",
    )
    .bind(goal_id)
    .bind(request.target.kind.as_str())
    .bind(&request.target.host_id)
    .bind(provider_session_id)
    .bind(now)
    .execute(&mut *conn)
    .await?;
    insert_dispatch(conn, goal_id, 1, 1, &request.instruction, now).await
}

/// Refuses, inside the transaction that moves an answer's work on (its admission, or the next
/// question), when the message `source` no longer answers `question_id`: a stop in between opened
/// the question again, so its owner answers it anew.
pub async fn require_answered_by(
    conn: &mut SqliteConnection,
    question_id: &str,
    source: &str,
) -> Result<(), SupervisorError> {
    let answered: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM supervisor_questions
          WHERE question_id = ? AND answered_by = ? AND status = 'answered')",
    )
    .bind(question_id)
    .bind(source)
    .fetch_one(conn)
    .await?;
    if answered {
        return Ok(());
    }
    Err(SupervisorError::AnswerReopened {
        question_id: question_id.to_owned(),
    })
}

pub fn source_id(adapter: ChannelProvider, source_message_id: &str) -> String {
    format!("{}:{source_message_id}", adapter.as_str())
}
