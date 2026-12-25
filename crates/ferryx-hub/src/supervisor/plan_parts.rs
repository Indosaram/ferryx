//! One owner command split into child goals. [`submit_plan`] stores the parent and every
//! [`PlanPart`] in one write transaction, or nothing.
//!
//! Dependencies are ordinary `child_goal` waits: the parent waits on every part, a part on the
//! parts it is `after`. A waiting goal keeps its first instruction unsent and is released to
//! `ready` by the wake scheduler once its waits are satisfied, so the parent's own worker starts
//! only after the parts ended. Parts are one level deep, and never get more than the parent's
//! grant.
use std::collections::{BTreeMap, BTreeSet};

use serde::Serialize;
use serde_json::{json, Value};
use sqlx::SqlitePool;
use uuid::Uuid;

use super::admission::{worker_instruction, AdmissionError, OperationClass};
use super::app_work::{requirements_from_call, MissingCheck};
use super::orchestration::PlanPart;
use super::{
    admit_in_tx, after_settle, goal_of, grant_json, insert_goal, insert_wait, lane_key_for,
    Admission, AdmitRequest, AdmitTerms, RunState, SupervisorError, SupervisorGoal,
    SupervisorRuntime, WaitKind,
};
use crate::goals::contract::RequirementSpec;
use crate::storage::{now_rfc3339, WriteTx};

/// `hub_meta` key prefix of the harness a part asked for.
const HARNESS_KEY: &str = "supervisor_part_harness:";

/// Why a plan was refused. Nothing was stored.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PlanRefusal {
    #[error("a plan needs at least one part")]
    Empty,
    #[error("part {key:?} is not valid: {reason}")]
    InvalidPart { key: String, reason: String },
    #[error("two parts have the key {key:?}")]
    DuplicateKey { key: String },
    #[error("part {key:?} is after {after:?}, which is not a part of this plan")]
    UnknownDependency { key: String, after: String },
    #[error("parts {keys:?} wait on each other")]
    DependencyCycle { keys: Vec<String> },
    #[error("part {key:?}: {reason}")]
    UncheckedRequirement { key: String, reason: String },
    #[error("part {key:?} has parts of its own; a plan is one level deep")]
    Nested { key: String },
    #[error("part {key:?} exceeds the command's permission scope: {reason}")]
    ScopeExceeded { key: String, reason: String },
}

impl PlanRefusal {
    pub fn code(&self) -> &'static str {
        match self {
            Self::Empty => "PLAN_EMPTY",
            Self::InvalidPart { .. } => "PLAN_INVALID_PART",
            Self::DuplicateKey { .. } => "PLAN_DUPLICATE_KEY",
            Self::UnknownDependency { .. } => "PLAN_UNKNOWN_DEPENDENCY",
            Self::DependencyCycle { .. } => "PLAN_DEPENDENCY_CYCLE",
            Self::UncheckedRequirement { .. } => "PLAN_CHECK_INVALID",
            Self::Nested { .. } => "PLAN_NESTED",
            Self::ScopeExceeded { .. } => "PLAN_SCOPE_EXCEEDED",
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum PlanError {
    #[error(transparent)]
    Refused(#[from] PlanRefusal),
    #[error(transparent)]
    Store(#[from] SupervisorError),
}

impl From<PlanError> for AdmissionError {
    fn from(error: PlanError) -> Self {
        match error {
            PlanError::Refused(refusal) => AdmissionError::Refused {
                code: refusal.code(),
                message: refusal.to_string(),
            },
            PlanError::Store(error) => AdmissionError::Store(error),
        }
    }
}

/// Reads the parts a model or API caller sent. A part carrying parts is [`PlanRefusal::Nested`].
pub fn parse_parts(values: &[Value]) -> Result<Vec<PlanPart>, PlanRefusal> {
    values
        .iter()
        .map(|value| {
            let key = value
                .get("key")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            if value.get("parts").is_some() {
                return Err(PlanRefusal::Nested { key });
            }
            serde_json::from_value(value.clone()).map_err(|error| PlanRefusal::InvalidPart {
                key,
                reason: error.to_string(),
            })
        })
        .collect()
}

/// Keys are unique, `after` names other parts without a cycle, and every write scope stays
/// inside the repository and the grant.
fn check_shape(parts: &[PlanPart], grant: &[OperationClass]) -> Result<(), PlanRefusal> {
    if parts.is_empty() {
        return Err(PlanRefusal::Empty);
    }
    let mut keys = BTreeSet::new();
    for part in parts {
        let key = &part.key;
        if key.is_empty() || key.trim() != key || part.title.trim().is_empty() {
            return Err(PlanRefusal::InvalidPart {
                key: key.clone(),
                reason: "a part needs a trimmed key and a title".into(),
            });
        }
        if part.requirements.is_empty() {
            return Err(PlanRefusal::UncheckedRequirement {
                key: key.clone(),
                reason: "a part needs at least one requirement with a check".into(),
            });
        }
        if !keys.insert(key.as_str()) {
            return Err(PlanRefusal::DuplicateKey { key: key.clone() });
        }
        if !part.write_scope.is_empty() && !grant.contains(&OperationClass::Edit) {
            return Err(PlanRefusal::ScopeExceeded {
                key: key.clone(),
                reason: "it writes files, and the command grants no edit".into(),
            });
        }
        if let Some(path) = part.write_scope.iter().find(|path| !inside_repository(path)) {
            return Err(PlanRefusal::ScopeExceeded {
                key: key.clone(),
                reason: format!("{path:?} is not a path inside the repository"),
            });
        }
    }
    for part in parts {
        if let Some(after) = part.after.iter().find(|after| !keys.contains(after.as_str())) {
            return Err(PlanRefusal::UnknownDependency {
                key: part.key.clone(),
                after: after.clone(),
            });
        }
    }
    let mut pending: BTreeMap<&str, BTreeSet<&str>> = parts
        .iter()
        .map(|part| {
            (
                part.key.as_str(),
                part.after.iter().map(String::as_str).collect(),
            )
        })
        .collect();
    while !pending.is_empty() {
        let free: Vec<&str> = pending
            .iter()
            .filter(|(_, after)| after.iter().all(|key| !pending.contains_key(key)))
            .map(|(key, _)| *key)
            .collect();
        if free.is_empty() {
            return Err(PlanRefusal::DependencyCycle {
                keys: pending.keys().map(|key| (*key).to_owned()).collect(),
            });
        }
        for key in free {
            pending.remove(key);
        }
    }
    Ok(())
}

/// A relative path that never leaves its root, in either separator style.
fn inside_repository(path: &str) -> bool {
    !path.trim().is_empty()
        && !path.starts_with(['/', '\\'])
        && path.chars().nth(1) != Some(':')
        && !path.split(['/', '\\']).any(|component| component == "..")
}

/// One part ready to be written.
struct Child<'a> {
    part: &'a PlanPart,
    goal_id: Uuid,
    request: AdmitRequest,
}

fn child<'a>(parent: &AdmitRequest, part: &'a PlanPart) -> Result<Child<'a>, PlanRefusal> {
    let requirements: Vec<RequirementSpec> =
        requirements_from_call(&part.requirements, &part.checks, MissingCheck::Refuse).map_err(
            |rejection| PlanRefusal::UncheckedRequirement {
                key: part.key.clone(),
                reason: rejection.message,
            },
        )?;
    let mut task = format!(
        "{}\n\nThis is part `{}` of the owner's command below; other workers do the other parts. Do only this part.",
        part.title.trim(),
        part.key
    );
    if !part.write_scope.is_empty() {
        task.push_str(&format!(
            " Change files only under: {}.",
            part.write_scope.join(", ")
        ));
    }
    let instruction = worker_instruction(
        &task,
        &requirements,
        &parent.body,
        None,
        &parent.cwd,
        &parent.target.host_id,
        &parent.operation_grant,
    );
    Ok(Child {
        part,
        goal_id: Uuid::new_v4(),
        request: AdmitRequest {
            title: part.title.trim().to_owned(),
            instruction,
            requirements,
            ..parent.clone()
        },
    })
}

/// Stores `parent` and its `parts` in one transaction and returns the parent's admission. A
/// replay of the parent's request writes nothing. `terms.owner_hold` holds the parent and every
/// part for the owner.
pub async fn submit_plan(
    pool: &SqlitePool,
    rt: &SupervisorRuntime,
    parent: &AdmitRequest,
    terms: &AdmitTerms,
    parts: &[PlanPart],
) -> Result<Admission, PlanError> {
    check_shape(parts, &parent.operation_grant)?;
    let children = parts
        .iter()
        .map(|part| child(parent, part))
        .collect::<Result<Vec<_>, _>>()?;
    for child in &children {
        child
            .request
            .validate()
            .map_err(|error| PlanRefusal::InvalidPart {
                key: child.part.key.clone(),
                reason: error.to_string(),
            })?;
    }
    let mut parent = parent.clone();
    parent.instruction.push_str(
        "\n\nThis command was split into parts that other workers finish before you start:",
    );
    for child in &children {
        parent.instruction.push_str(&format!(
            "\n- {}: {}",
            child.part.key, child.request.title
        ));
    }
    parent
        .instruction
        .push_str("\nCheck their combined result against the done checks above; do not redo them.");
    parent.validate()?;

    let mut tx = pool.begin_write().await.map_err(SupervisorError::Sql)?;
    let admission = admit_in_tx(&mut tx, &parent, terms, None).await?;
    if admission.duplicate {
        return Ok(admission);
    }
    let parent_id = admission.receipt.goal_id.clone();
    let grant = grant_json(&parent)?;
    let now = now_rfc3339();
    let goal_ids: BTreeMap<&str, String> = children
        .iter()
        .map(|child| (child.part.key.as_str(), child.goal_id.to_string()))
        .collect();
    for (position, child) in children.iter().enumerate() {
        let goal_id = child.goal_id.to_string();
        let lane_key = lane_key_for(&child.goal_id);
        insert_goal(
            &mut tx,
            &child.request,
            &goal_id,
            &lane_key,
            &grant,
            None,
            &now,
        )
        .await?;
        let write_scope = serde_json::to_string(&child.part.write_scope)
            .map_err(|error| SupervisorError::Invalid(format!("write scope: {error}")))?;
        sqlx::query(
            "INSERT INTO supervisor_goal_parts(child_goal_id, parent_goal_id, part_key, position,
                    write_scope, role)
             VALUES(?,?,?,?,?,'work')",
        )
        .bind(&goal_id)
        .bind(&parent_id)
        .bind(&child.part.key)
        .bind(i64::try_from(position).unwrap_or(i64::MAX))
        .bind(&write_scope)
        .execute(&mut *tx)
        .await
        .map_err(SupervisorError::Sql)?;
        if let Some(harness) = &child.part.harness {
            sqlx::query("INSERT INTO hub_meta(key, value) VALUES(?, ?)")
                .bind(format!("{HARNESS_KEY}{goal_id}"))
                .bind(harness)
                .execute(&mut *tx)
                .await
                .map_err(SupervisorError::Sql)?;
        }
    }
    let supervisor_id = &parent.supervisor_id;
    for child in &children {
        let goal_id = child.goal_id.to_string();
        let after: BTreeSet<&str> = child.part.after.iter().map(String::as_str).collect();
        for key in &after {
            insert_wait(
                &mut tx,
                supervisor_id,
                &goal_id,
                WaitKind::ChildGoal,
                goal_ids.get(key).cloned(),
                None,
            )
            .await?;
        }
        insert_wait(
            &mut tx,
            supervisor_id,
            &parent_id,
            WaitKind::ChildGoal,
            Some(goal_id.clone()),
            None,
        )
        .await?;
        match &terms.owner_hold {
            Some(detail) => hold_new_goal(&mut tx, &goal_id, detail, &now).await?,
            None if !after.is_empty() => {
                wait_new_goal(&mut tx, &goal_id, after.len(), &now).await?
            }
            None => {}
        }
    }
    if terms.owner_hold.is_none() {
        wait_new_goal(&mut tx, &parent_id, children.len(), &now).await?;
    }
    tx.commit().await.map_err(SupervisorError::Sql)?;
    rt.changes().announce(&parent_id);
    for goal_id in goal_ids.values() {
        rt.changes().announce(goal_id);
    }
    if terms.owner_hold.is_some() {
        after_settle(pool, rt, &parent_id, RunState::AwaitingOwner).await;
    }
    Ok(admission)
}

/// A goal of a new plan waits with its first instruction unsent, at the same revision.
async fn wait_new_goal(
    conn: &mut sqlx::SqliteConnection,
    goal_id: &str,
    pending: usize,
    now: &str,
) -> Result<(), SupervisorError> {
    sqlx::query(
        "UPDATE supervisor_goals SET run_state = ?, state_detail = ?, updated_at = ?
         WHERE goal_id = ?",
    )
    .bind(RunState::WaitingChildren.as_str())
    .bind(format!(
        "{}: {pending} pending dependencies",
        super::wakes::WAITING_ON
    ))
    .bind(now)
    .bind(goal_id)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// The same end state admission leaves a held goal in.
async fn hold_new_goal(
    conn: &mut sqlx::SqliteConnection,
    goal_id: &str,
    detail: &str,
    now: &str,
) -> Result<(), SupervisorError> {
    sqlx::query(
        "UPDATE supervisor_goals SET run_state = ?, state_detail = ?, revision = 2, updated_at = ?
         WHERE goal_id = ?",
    )
    .bind(RunState::AwaitingOwner.as_str())
    .bind(detail)
    .bind(now)
    .bind(goal_id)
    .execute(&mut *conn)
    .await?;
    sqlx::query(
        "UPDATE supervisor_dispatches SET state = 'superseded', updated_at = ?
         WHERE goal_id = ? AND state = 'ready'",
    )
    .bind(now)
    .bind(goal_id)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// One part of a plan as status reads show it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PartStatus {
    pub goal_id: String,
    pub key: String,
    pub title: String,
    pub run_state: RunState,
    pub state_detail: Option<String>,
    pub after: Vec<String>,
    pub write_scope: Vec<String>,
    pub role: String,
    /// The harness the plan asked for; the hub's default when absent.
    pub harness: Option<String>,
}

type PartRow = (
    String,
    String,
    String,
    String,
    Option<String>,
    String,
    String,
    Option<String>,
);

/// The parts of `parent_goal_id` in plan order; empty for a goal that is not a plan's parent.
pub async fn parts_of(
    pool: &SqlitePool,
    parent_goal_id: &str,
) -> Result<Vec<PartStatus>, SupervisorError> {
    let rows: Vec<PartRow> = sqlx::query_as(
        "SELECT p.child_goal_id, p.part_key, l.title, g.run_state, g.state_detail, p.write_scope,
                p.role, m.value
           FROM supervisor_goal_parts p
           JOIN supervisor_goals g ON g.goal_id = p.child_goal_id
           JOIN lanes l ON l.key = g.lane_key
           LEFT JOIN hub_meta m ON m.key = ?2 || p.child_goal_id
          WHERE p.parent_goal_id = ?1 ORDER BY p.position",
    )
    .bind(parent_goal_id)
    .bind(HARNESS_KEY)
    .fetch_all(pool)
    .await?;
    let waits: Vec<(String, String)> = sqlx::query_as(
        "SELECT w.goal_id, c.part_key FROM supervisor_waits w
           JOIN supervisor_goal_parts p ON p.child_goal_id = w.goal_id
           JOIN supervisor_goal_parts c ON c.child_goal_id = w.child_goal_id
          WHERE p.parent_goal_id = ? ORDER BY w.rowid",
    )
    .bind(parent_goal_id)
    .fetch_all(pool)
    .await?;
    rows.into_iter()
        .map(
            |(goal_id, key, title, run_state, state_detail, write_scope, role, harness)| {
                Ok(PartStatus {
                    after: waits
                        .iter()
                        .filter(|(waiting, _)| *waiting == goal_id)
                        .map(|(_, key)| key.clone())
                        .collect(),
                    write_scope: serde_json::from_str(&write_scope).map_err(|error| {
                        SupervisorError::Invalid(format!(
                            "goal {goal_id} has an unreadable write scope: {error}"
                        ))
                    })?,
                    run_state: run_state.parse()?,
                    goal_id,
                    key,
                    title,
                    state_detail,
                    role,
                    harness,
                })
            },
        )
        .collect()
}

/// The harness a part asked for, for whoever starts its run.
pub async fn part_harness(
    pool: &SqlitePool,
    goal_id: &str,
) -> Result<Option<String>, SupervisorError> {
    Ok(sqlx::query_scalar("SELECT value FROM hub_meta WHERE key = ?")
        .bind(format!("{HARNESS_KEY}{goal_id}"))
        .fetch_optional(pool)
        .await?)
}

/// The parts of `parent_goal_id` that have not ended, as goals.
pub(in crate::supervisor) async fn open_parts(
    pool: &SqlitePool,
    parent_goal_id: &str,
) -> Result<Vec<SupervisorGoal>, SupervisorError> {
    let mut open = Vec::new();
    for part in parts_of(pool, parent_goal_id).await? {
        if let Some(goal) = goal_of(pool, &part.goal_id).await? {
            if !goal.run_state.is_terminal() {
                open.push(goal);
            }
        }
    }
    Ok(open)
}

/// The plan `goal_id` is a part of.
pub async fn parent_of(pool: &SqlitePool, goal_id: &str) -> Result<Option<String>, SupervisorError> {
    Ok(sqlx::query_scalar(
        "SELECT parent_goal_id FROM supervisor_goal_parts WHERE child_goal_id = ?",
    )
    .bind(goal_id)
    .fetch_optional(pool)
    .await?)
}

/// A goal as a status read reports it: a plan's parent lists its `parts`, a part names its
/// `parentGoalId`.
pub async fn goal_status(
    pool: &SqlitePool,
    goal: &SupervisorGoal,
) -> Result<Value, SupervisorError> {
    let mut status = serde_json::to_value(goal)
        .map_err(|error| SupervisorError::Invalid(error.to_string()))?;
    let parts = parts_of(pool, &goal.goal_id).await?;
    let parent = parent_of(pool, &goal.goal_id).await?;
    if let Some(fields) = status.as_object_mut() {
        if !parts.is_empty() {
            fields.insert("parts".into(), json!(parts));
        }
        if let Some(parent) = parent {
            fields.insert("parentGoalId".into(), json!(parent));
        }
    }
    Ok(status)
}

#[cfg(test)]
mod tests;
