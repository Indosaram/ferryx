use crate::supervisor::*;

/// Records one delivery receipt for a claimed intent. Accepted, started, settled and
/// uncertain are separate facts: acceptance never implies a start, and a receipt from a stale
/// generation is refused. A start or settle must name the binding's current provider session
/// and, once a run is recorded, that run. An `uncertain` dispatch can still be resolved to
/// started or settled by such a receipt, so restart reconciliation records a run that really
/// happened; its uncertain code and time stay as history. Repeating the receipt already
/// recorded is a no-op. Goal run-state moves are the caller's, through [`transition_goal`].
///
/// Only the newest possibly-transmitted dispatch of the goal's generation owns the binding's
/// run: a start marks it live, a settle ends it (`run_id` back to NULL). A dispatch counts as
/// possibly transmitted once claimed, unless it was `released` before transmission. A start or
/// settle for an older dispatch while a newer one was possibly transmitted is
/// `RECEIPT_OUT_OF_ORDER`: the older dispatch keeps its state, and only its evidence (run,
/// session, first observed start/settle time) is committed, never the binding, so a late
/// receipt can never take the live-run marker from the newer run or put a second dispatch in
/// flight. With no such newer dispatch, a late start for an owner-resolved uncertain dispatch
/// makes it the live run. A start or settle naming a run other than the binding's live one is
/// `RUN_MISMATCH`.
pub async fn record_receipt(
    pool: &SqlitePool,
    rt: &SupervisorRuntime,
    request_id: &str,
    generation: i64,
    receipt: &Receipt,
) -> Result<Dispatch, SupervisorError> {
    validate_receipt(receipt)?;
    let mut tx = pool.begin_write().await?;
    match apply_receipt(&mut tx, request_id, generation, receipt).await? {
        AppliedReceipt::Recorded(dispatch) => {
            tx.commit().await?;
            rt.changes().announce(&dispatch.goal_id);
            rt.poke_wakes();
            Ok(*dispatch)
        }
        // The older dispatch's evidence is kept; the receipt itself is refused.
        AppliedReceipt::EvidenceOnly(error) => {
            tx.commit().await?;
            Err(error)
        }
    }
}

pub(in crate::supervisor) fn validate_receipt(receipt: &Receipt) -> Result<(), SupervisorError> {
    if let Some((run_id, session)) = receipt.run() {
        require_id("run id", run_id, MAX_ID_CHARS)?;
        require_id("provider session id", session, MAX_ID_CHARS)?;
    }
    if let Receipt::Uncertain { code } = receipt {
        require_id("uncertain code", code, 128)?;
    }
    Ok(())
}

/// What [`apply_receipt`] wrote inside the caller's transaction.
pub(in crate::supervisor) enum AppliedReceipt {
    /// The receipt is recorded, or was already.
    Recorded(Box<Dispatch>),
    /// A late start or settle of an older dispatch: only its evidence was written, and the
    /// receipt itself is refused with this error.
    EvidenceOnly(SupervisorError),
}

/// [`record_receipt`]'s checks and writes, inside the caller's transaction. An `Err` wrote
/// nothing.
pub(in crate::supervisor) async fn apply_receipt(
    conn: &mut SqliteConnection,
    request_id: &str,
    generation: i64,
    receipt: &Receipt,
) -> Result<AppliedReceipt, SupervisorError> {
    // The lowest common write of every receipt (accepted, started, settled, uncertain), from
    // the dispatcher, the paired-host settle watch and the PTY observer alike.
    require_holder(request_id)?;
    let dispatch = require_dispatch(conn, request_id).await?;
    let binding = require_binding(conn, &dispatch.goal_id).await?;
    check_generation(dispatch.generation, generation)?;
    check_generation(binding.generation, generation)?;
    let to = receipt.state();
    if dispatch.state == to {
        let same = match receipt {
            Receipt::Started {
                run_id,
                provider_session_id,
            }
            | Receipt::Settled {
                run_id,
                provider_session_id,
            } => {
                dispatch.run_id.as_ref() == Some(run_id)
                    && dispatch.provider_session_id.as_ref() == Some(provider_session_id)
            }
            Receipt::Uncertain { code } => dispatch.uncertain_code.as_ref() == Some(code),
            Receipt::Accepted => true,
        };
        if same {
            return Ok(AppliedReceipt::Recorded(Box::new(dispatch)));
        }
    }
    if !receipt.allowed_from().contains(&dispatch.state) {
        return Err(SupervisorError::ReceiptOutOfOrder {
            request_id: request_id.to_owned(),
            from: dispatch.state,
            to,
        });
    }
    if let Some((run_id, session)) = receipt.run() {
        if binding.provider_session_id.as_deref() != Some(session) {
            return Err(SupervisorError::SessionMismatch {
                request_id: request_id.to_owned(),
                expected: binding.provider_session_id,
                actual: session.to_owned(),
            });
        }
        if let Some(recorded) = dispatch.run_id.as_deref() {
            if recorded != run_id {
                return Err(SupervisorError::RunMismatch {
                    request_id: request_id.to_owned(),
                    expected: dispatch.run_id.clone(),
                    actual: run_id.to_owned(),
                });
            }
        }
        let newer_transmitted: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM supervisor_dispatches
              WHERE goal_id = ? AND generation = ? AND id > ? AND claimed_at IS NOT NULL
                AND state <> 'released')",
        )
        .bind(&dispatch.goal_id)
        .bind(generation)
        .bind(dispatch.id)
        .fetch_one(&mut *conn)
        .await?;
        if newer_transmitted {
            let observed_at = if to == DispatchState::Started {
                "started_at"
            } else {
                "settled_at"
            };
            let sql = format!(
                "UPDATE supervisor_dispatches SET run_id = ?, provider_session_id = ?,
                        {observed_at} = COALESCE({observed_at}, ?), updated_at = ?
                 WHERE id = ?"
            );
            let now = now_rfc3339();
            sqlx::query(&sql)
                .bind(run_id)
                .bind(session)
                .bind(&now)
                .bind(&now)
                .bind(dispatch.id)
                .execute(&mut *conn)
                .await?;
            return Ok(AppliedReceipt::EvidenceOnly(
                SupervisorError::ReceiptOutOfOrder {
                    request_id: request_id.to_owned(),
                    from: dispatch.state,
                    to,
                },
            ));
        }
        if let Some(bound) = binding.run_id.as_deref() {
            if bound != run_id {
                return Err(SupervisorError::RunMismatch {
                    request_id: request_id.to_owned(),
                    expected: binding.run_id.clone(),
                    actual: run_id.to_owned(),
                });
            }
        }
    }
    let now = now_rfc3339();
    let mut updated = dispatch;
    updated.state = to;
    match receipt {
        Receipt::Started {
            run_id,
            provider_session_id,
        }
        | Receipt::Settled {
            run_id,
            provider_session_id,
        } => {
            let observed_at = if to == DispatchState::Started {
                "started_at"
            } else {
                "settled_at"
            };
            let sql = format!(
                "UPDATE supervisor_dispatches SET state = ?, run_id = ?, provider_session_id = ?,
                        {observed_at} = ?, updated_at = ?
                 WHERE id = ?"
            );
            sqlx::query(&sql)
                .bind(to.as_str())
                .bind(run_id)
                .bind(provider_session_id)
                .bind(&now)
                .bind(&now)
                .bind(updated.id)
                .execute(&mut *conn)
                .await?;
            // This dispatch is the newest claimed one and the binding holds no other run.
            let bound_run = (to == DispatchState::Started).then_some(run_id);
            sqlx::query(
                "UPDATE supervisor_execution_bindings SET run_id = ?, updated_at = ?
                 WHERE goal_id = ? AND generation = ? AND (run_id IS NULL OR run_id = ?)",
            )
            .bind(bound_run)
            .bind(&now)
            .bind(&updated.goal_id)
            .bind(generation)
            .bind(run_id)
            .execute(&mut *conn)
            .await?;
            updated.run_id = Some(run_id.clone());
            updated.provider_session_id = Some(provider_session_id.clone());
            if to == DispatchState::Started {
                updated.started_at = Some(now);
            } else {
                updated.settled_at = Some(now);
            }
        }
        Receipt::Accepted => {
            sqlx::query(
                "UPDATE supervisor_dispatches SET state = 'accepted', accepted_at = ?,
                        updated_at = ?
                 WHERE id = ?",
            )
            .bind(&now)
            .bind(&now)
            .bind(updated.id)
            .execute(&mut *conn)
            .await?;
            updated.accepted_at = Some(now);
        }
        Receipt::Uncertain { code } => {
            sqlx::query(
                "UPDATE supervisor_dispatches SET state = 'uncertain', uncertain_code = ?,
                        uncertain_at = ?, updated_at = ?
                 WHERE id = ?",
            )
            .bind(code)
            .bind(&now)
            .bind(&now)
            .bind(updated.id)
            .execute(&mut *conn)
            .await?;
            updated.uncertain_code = Some(code.clone());
            updated.uncertain_at = Some(now);
        }
    }
    Ok(AppliedReceipt::Recorded(Box::new(updated)))
}

/// Records a causal start in one transaction: accepted (unless already recorded), started
/// with the run and provider session the target named, and the goal's move from
/// `dispatching` to `running` at its current revision. A goal that entered an owner hold
/// after the claim keeps the hold, since the worker runs anyway and the owner decides; the
/// start is still recorded. Any refusal (a stale generation, a session or run mismatch, a goal
/// in another state) or store error writes nothing, so a started dispatch never exists
/// without its goal running or owner-held, and no settle can land between the two. The one
/// exception is a late start of a dispatch a newer one superseded (`RECEIPT_OUT_OF_ORDER`):
/// as in [`record_receipt`], its evidence (and its accepted stage) is committed and the start
/// itself is refused, so no goal moves.
pub async fn record_start(
    pool: &SqlitePool,
    rt: &SupervisorRuntime,
    request_id: &str,
    generation: i64,
    run_id: &str,
    provider_session_id: &str,
) -> Result<Dispatch, SupervisorError> {
    let started = Receipt::Started {
        run_id: run_id.to_owned(),
        provider_session_id: provider_session_id.to_owned(),
    };
    validate_receipt(&started)?;
    let mut tx = pool.begin_write().await?;
    let claimed = require_dispatch(&mut tx, request_id).await?;
    if claimed.state == DispatchState::Claimed {
        if let AppliedReceipt::EvidenceOnly(error) =
            apply_receipt(&mut tx, request_id, generation, &Receipt::Accepted).await?
        {
            return Err(error);
        }
    }
    let dispatch = match apply_receipt(&mut tx, request_id, generation, &started).await? {
        AppliedReceipt::Recorded(dispatch) => *dispatch,
        AppliedReceipt::EvidenceOnly(error) => {
            tx.commit().await?;
            return Err(error);
        }
    };
    let goal = require_goal(&mut tx, &dispatch.goal_id).await?;
    if !goal.run_state.is_owner_hold() {
        transition_goal_in(
            &mut tx,
            rt,
            &dispatch.goal_id,
            goal.revision,
            RunState::Dispatching,
            RunState::Running,
            None,
        )
        .await?;
    }
    // The causal start and the lane's move to working commit together: a started run's lane is
    // never left `queued`, out of lane oversight's sight.
    crate::lanes::state::project_working_in(&mut tx, &goal.lane_key, "supervisor dispatch")
        .await
        .map_err(|error| SupervisorError::Invalid(error.to_string()))?;
    tx.commit().await?;
    rt.changes().announce(&dispatch.goal_id);
    rt.poke_wakes();
    Ok(dispatch)
}
