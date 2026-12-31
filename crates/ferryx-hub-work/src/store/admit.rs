//! The first command of a goal: its rows, and the replay of a request admitted before.

use std::collections::BTreeSet;

use ferryx_hub_core::archive::sha256_hex;
use ferryx_hub_core::supervisor::{
    dispatch_request_id, lane_key_for, AdmissionReceipt, AdmitRequest, BoundSession,
    ChannelProvider, SupervisorError,
};
use sqlx::{Connection, SqliteConnection};
use uuid::Uuid;

use super::{require_holder, Applied, Context, Run, StoreError};
use crate::{BlockKind, BlockRef, Command, Work};

/// One goal to create. The caller has checked, in the same write transaction, that the
/// request's owner, project, host and channel may admit it.
pub struct NewGoal<'a> {
    pub request: &'a AdmitRequest,
    pub goal_id: Uuid,
    /// The dedupe key: the request's message id, or that of one work item of it.
    pub source_message_id: &'a str,
    /// The lane's typed checks, as `lanes.done_signals` holds them.
    pub done_signals: &'a str,
    /// A pane the owner chose.
    pub session: Option<&'a BoundSession>,
    /// The chosen pane runs the work already; it is watched and never typed into.
    pub observed: bool,
    pub blocks: Vec<(BlockKind, Option<BlockRef>)>,
}

/// The receipt of an earlier admission of this source message, if it is a replay of the same
/// request: the same supervisor and owner (`CROSS_OWNER` otherwise) and the same body
/// (`REQUEST_CONFLICT` otherwise). `None` when the message was never admitted.
///
/// # Errors
/// The two refusals above, and storage errors.
pub async fn replayed(
    conn: &mut SqliteConnection,
    supervisor_id: &str,
    owner_principal: &str,
    source_adapter: ChannelProvider,
    source_message_id: &str,
    body: &str,
) -> Result<Option<AdmissionReceipt>, StoreError> {
    type Row = (String, String, String, String, String, i64, i64, String);
    let row: Option<Row> = sqlx::query_as(
        "SELECT r.supervisor_id, r.owner_principal, r.body_sha256, r.goal_id, g.lane_key,
                r.admitted_revision, g.revision, r.created_at
         FROM supervisor_requests r JOIN supervisor_goals g ON g.goal_id = r.goal_id
         WHERE r.source_adapter = ? AND r.source_message_id = ?",
    )
    .bind(source_adapter.as_str())
    .bind(source_message_id)
    .fetch_optional(conn)
    .await?;
    let Some((admitted_by, admitted_owner, hash, goal_id, lane_key, admitted, current, at)) = row
    else {
        return Ok(None);
    };
    if admitted_by != supervisor_id || admitted_owner != owner_principal {
        return Err(SupervisorError::CrossOwner(format!(
            "{source_adapter} message {source_message_id}"
        ))
        .into());
    }
    if hash != sha256_hex(body) {
        return Err(SupervisorError::RequestBodyChanged {
            source_adapter,
            source_message_id: source_message_id.to_owned(),
            goal_id,
            revision: current,
        }
        .into());
    }
    Ok(Some(AdmissionReceipt {
        supervisor_id: admitted_by,
        dispatch_request_id: dispatch_request_id(&goal_id, admitted, 1),
        goal_id,
        lane_key,
        source_adapter,
        source_message_id: source_message_id.to_owned(),
        revision: admitted,
        admitted_at: at,
    }))
}

/// Admits one goal inside the caller's write transaction: lane, contract, goal, binding,
/// request and the `Admit` command, all or none. A replay returns the first receipt and writes
/// nothing; its [`Applied`] is empty.
///
/// # Errors
/// [`StoreError`]; the caller's transaction is as it was.
pub async fn admit_in(
    conn: &mut SqliteConnection,
    context: &Context<'_>,
    new: &NewGoal<'_>,
) -> Result<(AdmissionReceipt, Applied), StoreError> {
    let request = new.request;
    request.validate()?;
    let mut savepoint = conn.begin().await?;
    if let Some(receipt) = replayed(
        &mut savepoint,
        &request.supervisor_id,
        &request.owner_principal,
        request.source_adapter,
        new.source_message_id,
        &request.body,
    )
    .await?
    {
        return Ok((receipt, Applied::default()));
    }
    let (lane_key, admitted_at, applied) = create(&mut savepoint, context, new).await?;
    let goal_id = new.goal_id.to_string();
    sqlx::query(
        "INSERT INTO supervisor_requests(source_adapter, source_message_id, body, body_sha256,
                supervisor_id, goal_id, owner_principal, channel_binding_id, admitted_revision,
                created_at)
         VALUES(?,?,?,?,?,?,?,?,1,?)",
    )
    .bind(request.source_adapter.as_str())
    .bind(new.source_message_id)
    .bind(&request.body)
    .bind(sha256_hex(&request.body))
    .bind(&request.supervisor_id)
    .bind(&goal_id)
    .bind(&request.owner_principal)
    .bind(&request.channel_binding_id)
    .bind(&admitted_at)
    .execute(&mut *savepoint)
    .await?;
    savepoint.commit().await?;
    Ok((
        AdmissionReceipt {
            supervisor_id: request.supervisor_id.clone(),
            dispatch_request_id: dispatch_request_id(&goal_id, 1, 1),
            goal_id,
            lane_key,
            source_adapter: request.source_adapter,
            source_message_id: new.source_message_id.to_owned(),
            revision: 1,
            admitted_at,
        },
        applied,
    ))
}

/// [`admit_in`] for a part of a plan: the owner asked for the plan, so a part has no request
/// row of its own. `source_message_id` is not stored.
///
/// # Errors
/// [`StoreError`]; the caller's transaction is as it was.
pub async fn admit_part_in(
    conn: &mut SqliteConnection,
    context: &Context<'_>,
    new: &NewGoal<'_>,
) -> Result<Applied, StoreError> {
    new.request.validate()?;
    let mut savepoint = conn.begin().await?;
    let (_, _, applied) = create(&mut savepoint, context, new).await?;
    savepoint.commit().await?;
    Ok(applied)
}

/// The goal's rows and its `Admit` command; returns its lane key and admission time.
async fn create(
    conn: &mut SqliteConnection,
    context: &Context<'_>,
    new: &NewGoal<'_>,
) -> Result<(String, String, Applied), StoreError> {
    let request = new.request;
    if let Some(session) = new.session {
        require_free_session(conn, session).await?;
    } else if new.observed {
        return Err(SupervisorError::Invalid(
            "a handed-over goal needs the session it observes".into(),
        )
        .into());
    }
    let goal_id = new.goal_id.to_string();
    let lane_key = lane_key_for(&new.goal_id);
    let admitted_at = ferryx_hub_core::storage::now_rfc3339();
    insert_rows(conn, new, &goal_id, &lane_key, &admitted_at).await?;

    let command = Command::Admit {
        instruction: request.instruction.clone(),
        observed: new
            .session
            .filter(|_| new.observed)
            .map(|s| s.session_id.clone()),
        blocks: new.blocks.clone(),
        chosen: new
            .session
            .filter(|_| !new.observed)
            .map(|s| s.session_id.clone()),
    };
    require_holder(&goal_id, &command)?;
    let mut work = Work::new(&goal_id);
    work.max_rework = request.turn_limit;
    (work.next_block_id, work.next_wait_id) = next_ids(conn).await?;
    let mut run = Run {
        conn,
        context,
        applied: Applied::default(),
        cancelling: BTreeSet::new(),
        cancelled: BTreeSet::new(),
    };
    run.execute(&work, &command).await?;
    Ok((lane_key, admitted_at, run.applied))
}

/// Under the write lock: of two admissions choosing the same pane exactly one commits.
async fn require_free_session(
    conn: &mut SqliteConnection,
    session: &BoundSession,
) -> Result<(), StoreError> {
    let holder: Option<String> = sqlx::query_scalar(
        "SELECT b.goal_id FROM supervisor_execution_bindings b
           JOIN supervisor_goals g ON g.goal_id = b.goal_id
          WHERE b.kind = 'pty' AND b.host_id = ? AND b.provider_session_id = ?
            AND g.phase NOT IN ('done','cancelled')
          LIMIT 1",
    )
    .bind(&session.host_id)
    .bind(&session.session_id)
    .fetch_optional(conn)
    .await?;
    match holder {
        Some(goal_id) => Err(SupervisorError::SessionAlreadyBound {
            host_id: session.host_id.clone(),
            session_id: session.session_id.clone(),
            goal_id,
        }
        .into()),
        None => Ok(()),
    }
}

/// The rows `Admit` starts from: everything about the goal that is not work state.
async fn insert_rows(
    conn: &mut SqliteConnection,
    new: &NewGoal<'_>,
    goal_id: &str,
    lane_key: &str,
    at: &str,
) -> Result<(), StoreError> {
    let request = new.request;
    let grant = serde_json::to_string(&request.operation_grant)
        .map_err(|error| SupervisorError::Invalid(format!("operation grant: {error}")))?;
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
    .bind(new.done_signals)
    .bind(at)
    .execute(&mut *conn)
    .await?;
    sqlx::query("INSERT INTO lane_goal(lane_key, mode, turn_limit, updated_at) VALUES(?,?,?,?)")
        .bind(lane_key)
        .bind(request.mode.as_str())
        .bind(i64::from(request.turn_limit))
        .bind(at)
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
        .bind(at)
        .execute(&mut *conn)
        .await?;
    }
    sqlx::query(
        "INSERT INTO supervisor_goals(goal_id, supervisor_id, project_id, lane_key,
                owner_principal, revision, operation_grant, created_at, updated_at)
         VALUES(?,?,?,?,?,1,?,?,?)",
    )
    .bind(goal_id)
    .bind(&request.supervisor_id)
    .bind(&request.project_id)
    .bind(lane_key)
    .bind(&request.owner_principal)
    .bind(grant)
    .bind(at)
    .bind(at)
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
    .bind(new.session.map(|s| s.session_id.as_str()))
    .bind(at)
    .execute(conn)
    .await?;
    Ok(())
}

/// The ids the next block and wait of any goal take.
async fn next_ids(conn: &mut SqliteConnection) -> Result<(u64, u64), StoreError> {
    let (block, wait): (i64, i64) = sqlx::query_as(
        "SELECT coalesce((SELECT seq FROM sqlite_sequence WHERE name = 'work_blocks'), 0) + 1,
                coalesce((SELECT max(rowid) FROM supervisor_waits), 0) + 1",
    )
    .fetch_one(conn)
    .await?;
    Ok((super::codec::uint(block)?, super::codec::uint(wait)?))
}
