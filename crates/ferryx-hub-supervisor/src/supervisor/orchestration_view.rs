//! What the owner sees and sets about orchestrated work: parent goals with their parts, the
//! registered harnesses, the core choice, limits, autonomy rules, usage limits, the backlog, delivery
//! and the stop.
//!
//! Harnesses come only from the running agent host; nothing here names one.

use std::collections::HashMap;

use chrono::Utc;
use serde::Deserialize;
use serde_json::{json, Value};
use sqlx::SqlitePool;

use super::autonomy_rules::{self, Action, Decision};
use super::backlog::{self, BacklogItem, State};
use super::core_agent::{self, CoreChoice, CoreSettings, CoreStatus, SupervisorCore};
use super::delivery_report;
use super::goal_delivery::{self, Mode};
use super::goal_report::{uncertain_words, unconfirmed_correction_words};
use super::orchestration::HarnessInfo;
use super::usage_limits::{self, Scope};
use super::{owner_commands, SupervisorError, SupervisorRuntime};
use crate::error::{HubError, Result};
use ferryx_hub_proto::harness::{host_harness, pane_agent};
use ferryx_hub_work::{DispatchState, Phase};

/// Parent goals listed: open ones first, then the latest ended ones.
const MAX_PARENTS: i64 = 30;

/// One owner setting change. `None` in a value field removes the row.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(tag = "op")]
pub enum OwnerChange {
    #[serde(rename = "setCore", rename_all = "camelCase")]
    Core {
        #[serde(default)]
        core: Option<String>,
        /// `None` is the harness's own default model, here and for the fallback.
        #[serde(default)]
        core_model: Option<String>,
        #[serde(default)]
        fallback: Option<String>,
        #[serde(default)]
        fallback_model: Option<String>,
    },
    #[serde(rename = "setLimit", rename_all = "camelCase")]
    Limit {
        harness_id: String,
        /// `''` is every account.
        #[serde(default)]
        account_id: String,
        #[serde(default)]
        max_running: Option<u32>,
    },
    #[serde(rename = "setBin", rename_all = "camelCase")]
    Bin {
        harness_id: String,
        /// The program that runs the harness on the supervisor's computer; `None` leaves finding
        /// it to the harness's driver.
        #[serde(default)]
        path: Option<String>,
    },
    #[serde(rename = "setRule", rename_all = "camelCase")]
    Rule {
        /// `''` is every project.
        #[serde(default)]
        project_id: String,
        action: String,
        #[serde(default)]
        decision: Option<String>,
    },
    #[serde(rename = "setUsageLimit", rename_all = "camelCase")]
    UsageLimit {
        scope: String,
        #[serde(default)]
        max_tokens: Option<u64>,
    },
    #[serde(rename = "setBacklogPriority", rename_all = "camelCase")]
    BacklogPriority { item_id: String, priority: i64 },
    /// A started item's goal is cancelled with it.
    #[serde(rename = "cancelBacklogItem", rename_all = "camelCase")]
    BacklogCancel { item_id: String },
    #[serde(rename = "answerBacklogItem", rename_all = "camelCase")]
    BacklogAnswer { item_id: String, text: String },
    #[serde(rename = "setBacklogPaused")]
    BacklogPaused { paused: bool },
    /// How many goals the backlog keeps open at once.
    #[serde(rename = "setBacklogLimit", rename_all = "camelCase")]
    BacklogLimit { max_open: i64 },
    /// How later deliveries happen.
    #[serde(rename = "setDelivery", rename_all = "camelCase")]
    DeliveryMode {
        /// `''` is every project.
        #[serde(default)]
        project_id: String,
        #[serde(default)]
        mode: Option<String>,
    },
    #[serde(rename = "retryDelivery", rename_all = "camelCase")]
    DeliveryRetry { goal_id: String },
    #[serde(rename = "answerDelivery", rename_all = "camelCase")]
    DeliveryAnswer { goal_id: String, approve: bool },
}

fn registered<'a>(harnesses: &'a [HarnessInfo], id: &str) -> Result<&'a HarnessInfo> {
    harnesses
        .iter()
        .find(|harness| harness.id == id)
        .ok_or_else(|| HubError::config(format!("harness {id} is not registered")))
}

/// Removes the limits of `agent` for `account`, also those saved under an earlier harness id that
/// reads as `agent` ([`pane_agent`]).
async fn remove_limits(pool: &SqlitePool, agent: &str, account: &str) -> Result<()> {
    let stored: Vec<String> =
        sqlx::query_scalar("SELECT harness_id FROM supervisor_harness_limits WHERE account_id = ?")
            .bind(account)
            .fetch_all(pool)
            .await?;
    for harness in stored
        .into_iter()
        .filter(|harness| pane_agent(harness) == agent)
    {
        sqlx::query(
            "DELETE FROM supervisor_harness_limits WHERE harness_id = ? AND account_id = ?",
        )
        .bind(&harness)
        .bind(account)
        .execute(pool)
        .await?;
    }
    Ok(())
}

/// `settings` with each harness read as the pane agent it runs as.
fn as_pane_agents(mut settings: CoreSettings) -> CoreSettings {
    settings.core.harness = pane_agent(&settings.core.harness);
    if let Some(fallback) = settings.fallback.as_mut() {
        fallback.harness = pane_agent(&fallback.harness);
    }
    settings
}

/// A refusal is the caller's to read; a storage failure stays one.
fn refusal_error(error: SupervisorError) -> HubError {
    match error {
        SupervisorError::Sql(_) | SupervisorError::Storage(_) => error.into(),
        refused => HubError::config(refused.to_string()),
    }
}

/// Refuses a setting for a project that does not exist; "" stands for every project.
async fn require_known_project(pool: &SqlitePool, project_id: &str) -> Result<()> {
    if project_id.is_empty() {
        return Ok(());
    }
    let known: Option<i64> =
        sqlx::query_scalar("SELECT 1 FROM supervisor_projects WHERE project_id = ?")
            .bind(project_id)
            .fetch_optional(pool)
            .await?;
    match known {
        Some(_) => Ok(()),
        None => Err(HubError::config(format!("unknown project {project_id}"))),
    }
}

/// The item a change names, refused when it does not exist or has already ended.
async fn open_item(pool: &SqlitePool, item_id: &str) -> Result<BacklogItem> {
    let item = backlog::get(pool, item_id)
        .await
        .map_err(refusal_error)?
        .ok_or_else(|| {
            HubError::config(crate::locale::text(
                &format!("백로그에 없는 항목입니다: {item_id}"),
                &format!("There is no backlog item {item_id}."),
            ))
        })?;
    if !item.state.is_open() {
        let title = &item.title;
        let (korean, english) = if item.state == State::Done {
            ("완료된", "done")
        } else {
            ("취소된", "cancelled")
        };
        return Err(HubError::config(crate::locale::text(
            &format!("이미 {korean} 항목입니다: {title}"),
            &format!("\"{title}\" is already {english}."),
        )));
    }
    Ok(item)
}

/// The refusal of a write that found the item no longer as [`open_item`] read it.
fn item_changed() -> HubError {
    HubError::config(crate::locale::text(
        "그사이 항목이 바뀌었습니다. 다시 확인해 주세요.",
        "The item changed in the meantime. Check it again.",
    ))
}

/// Saves one owner setting. A harness must be one the host reports; a new core choice must also
/// be available. A backlog change that can start work wakes `rt`'s dispatcher.
pub async fn apply(
    pool: &SqlitePool,
    rt: &SupervisorRuntime,
    change: OwnerChange,
    harnesses: &[HarnessInfo],
) -> Result<()> {
    match change {
        OwnerChange::Core {
            core,
            core_model,
            fallback,
            fallback_model,
        } => {
            let core = core.ok_or_else(|| HubError::config("choose a core harness"))?;
            if fallback.as_ref() == Some(&core) {
                return Err(HubError::config(
                    "the fallback core must differ from the core",
                ));
            }
            let before = core_agent::load_settings(pool).await?;
            let (was_core, was_fallback) = match before {
                Some(settings) => (Some(settings.core), settings.fallback),
                None => (None, None),
            };
            // A harness already chosen stays choosable while unavailable.
            let choose = |id: String,
                          model: Option<String>,
                          was: Option<CoreChoice>|
             -> Result<CoreChoice> {
                let kept = was.is_some_and(|was| pane_agent(&was.harness) == id);
                if !kept {
                    let info = registered(harnesses, &id)?;
                    if !info.available {
                        return Err(HubError::config(format!("harness {id} is not available")));
                    }
                }
                let model = model
                    .map(|model| model.trim().to_owned())
                    .filter(|model| !model.is_empty());
                // M-3: a model the agent cannot be started on is refused when it is chosen, not
                // when the core or its fallback first has to run.
                if let Some(model) = &model {
                    if super::lane_launch::model_args(&pane_agent(&id), model).is_none() {
                        return Err(HubError::config(format!(
                            "{id} cannot be started on the model {model}: Ferryx knows no model flag for it, so leave its model empty"
                        )));
                    }
                }
                Ok(CoreChoice { harness: id, model })
            };
            let settings = CoreSettings {
                core: choose(core, core_model, was_core)?,
                fallback: fallback
                    .map(|id| choose(id, fallback_model, was_fallback))
                    .transpose()?,
            };
            core_agent::save_settings(pool, &settings).await?;
        }
        OwnerChange::Limit {
            harness_id,
            account_id,
            max_running,
        } => match max_running {
            None => {
                remove_limits(pool, &harness_id, &account_id).await?;
            }
            Some(0) => return Err(HubError::config("a limit must be at least 1")),
            Some(max) => {
                registered(harnesses, &harness_id)?;
                remove_limits(pool, &harness_id, &account_id).await?;
                sqlx::query(
                    "INSERT INTO supervisor_harness_limits(harness_id, account_id, max_running)
                     VALUES(?, ?, ?)
                     ON CONFLICT(harness_id, account_id)
                     DO UPDATE SET max_running = excluded.max_running",
                )
                .bind(&harness_id)
                .bind(&account_id)
                .bind(i64::from(max))
                .execute(pool)
                .await?;
            }
        },
        OwnerChange::Bin { harness_id, path } => {
            let path = path
                .map(|path| path.trim().to_owned())
                .filter(|path| !path.is_empty());
            if let Some(path) = path.clone() {
                registered(harnesses, &harness_id)?;
                let program = path.clone();
                let found = crate::running_bot::spawn_blocking(move || {
                    let program = std::path::Path::new(&program);
                    program.is_absolute() && program.is_file()
                })
                .await
                .map_err(|error| HubError::message(format!("the program check: {error}")))?;
                if !found {
                    return Err(HubError::config(format!(
                        "{path} is not the full path of a file on the supervisor's computer"
                    )));
                }
            }
            core_agent::set_owner_bin(pool, &host_harness(&harness_id), path).await?;
        }
        OwnerChange::Rule {
            project_id,
            action,
            decision,
        } => {
            let action = Action::parse(&action)
                .ok_or_else(|| HubError::config(format!("unknown action {action}")))?;
            let Some(decision) = decision else {
                autonomy_rules::remove_rule(pool, &project_id, action).await?;
                return Ok(());
            };
            let decision = Decision::parse(&decision)
                .ok_or_else(|| HubError::config(format!("unknown decision {decision}")))?;
            require_known_project(pool, &project_id).await?;
            autonomy_rules::set_rule(pool, &project_id, action, decision).await?;
        }
        OwnerChange::UsageLimit { scope, max_tokens } => {
            let scope = [Scope::Goal, Scope::Day]
                .into_iter()
                .find(|known| known.as_str() == scope)
                .ok_or_else(|| HubError::config(format!("unknown usage scope {scope}")))?;
            let max = max_tokens
                .map(|max| {
                    i64::try_from(max)
                        .ok()
                        .filter(|max| *max > 0)
                        .ok_or_else(|| HubError::config("a usage limit must be a positive number"))
                })
                .transpose()?;
            usage_limits::set_limit(pool, scope, max).await?;
        }
        OwnerChange::DeliveryMode { project_id, mode } => {
            let mode = mode
                .map(|mode| {
                    Mode::parse(&mode)
                        .ok_or_else(|| HubError::config(format!("unknown delivery mode {mode}")))
                })
                .transpose()?;
            require_known_project(pool, &project_id).await?;
            match mode {
                Some(mode) => goal_delivery::set_mode(pool, &project_id, mode).await?,
                None => {
                    goal_delivery::remove_mode(pool, &project_id).await?;
                }
            }
        }
        OwnerChange::DeliveryRetry { goal_id } => {
            delivery_report::retry(pool, rt, &goal_id)
                .await
                .map_err(refusal_error)?
                .map_err(HubError::config)?;
        }
        OwnerChange::DeliveryAnswer { goal_id, approve } => {
            delivery_report::answer(pool, rt, &goal_id, approve)
                .await
                .map_err(refusal_error)?
                .map_err(HubError::config)?;
        }
        OwnerChange::BacklogPriority { item_id, priority } => {
            open_item(pool, &item_id).await?;
            if !backlog::reprioritise(pool, &item_id, priority)
                .await
                .map_err(refusal_error)?
            {
                return Err(item_changed());
            }
            rt.poke_dispatcher();
        }
        OwnerChange::BacklogCancel { item_id } => {
            open_item(pool, &item_id).await?;
            let control = owner_commands::agent_control();
            if !backlog::cancel_item_and_goal(pool, rt, &item_id, None, control.as_ref())
                .await
                .map_err(refusal_error)?
            {
                return Err(item_changed());
            }
            rt.poke_dispatcher();
        }
        OwnerChange::BacklogAnswer { item_id, text } => {
            let item = open_item(pool, &item_id).await?;
            if item.state != State::Question {
                let title = &item.title;
                return Err(HubError::config(crate::locale::text(
                    &format!("답을 기다리는 항목이 아닙니다: {title}"),
                    &format!("\"{title}\" has no question to answer."),
                )));
            }
            let text = text.trim();
            if text.is_empty() {
                return Err(HubError::config(crate::locale::text(
                    "답변을 입력해 주세요.",
                    "Write an answer.",
                )));
            }
            if !backlog::answer(pool, &item_id, Some(text))
                .await
                .map_err(refusal_error)?
            {
                return Err(item_changed());
            }
            rt.poke_dispatcher();
        }
        OwnerChange::BacklogPaused { paused } => {
            backlog::set_paused(pool, paused)
                .await
                .map_err(refusal_error)?;
            if !paused {
                rt.poke_dispatcher();
            }
        }
        OwnerChange::BacklogLimit { max_open } => {
            backlog::set_max_open(pool, max_open)
                .await
                .map_err(refusal_error)?;
            rt.poke_dispatcher();
        }
    }
    Ok(())
}

#[derive(sqlx::FromRow)]
struct GoalRow {
    goal_id: String,
    project_id: String,
    title: String,
    run_state: String,
    state_detail: Option<String>,
    updated_at: String,
}

#[derive(sqlx::FromRow)]
struct PartRow {
    #[sqlx(flatten)]
    goal: GoalRow,
    part_key: String,
    write_scope: String,
    role: String,
}

#[derive(sqlx::FromRow)]
struct RunRow {
    attempt: i64,
    harness_id: String,
    account_id: String,
    state: String,
    failure: Option<String>,
    queued_reason: Option<String>,
}

/// The fields a parent goal and a part share: its state, latest run, tokens and the reason it
/// waits or failed.
async fn goal_entry(pool: &SqlitePool, goal: GoalRow) -> Result<serde_json::Map<String, Value>> {
    let run: Option<RunRow> = sqlx::query_as(
        "SELECT attempt, harness_id, account_id, state, failure, queued_reason
         FROM supervisor_goal_runs WHERE goal_id = ? ORDER BY attempt DESC LIMIT 1",
    )
    .bind(&goal.goal_id)
    .fetch_optional(pool)
    .await?;
    let tokens = usage_limits::of_goal(pool, &goal.goal_id).await?.known;
    // Parts this goal still waits for, by their plan key; other waits by their event.
    let waiting_on: Vec<String> = sqlx::query_scalar(
        "SELECT COALESCE(p.part_key, w.child_goal_id, w.event_key)
         FROM supervisor_waits w
         LEFT JOIN supervisor_goal_parts p ON p.child_goal_id = w.child_goal_id
         WHERE w.goal_id = ? AND w.state = 'pending'
         ORDER BY p.position, w.created_at",
    )
    .bind(&goal.goal_id)
    .fetch_all(pool)
    .await?;
    let reason = run
        .as_ref()
        .and_then(|run| match run.state.as_str() {
            "queued" => run.queued_reason.clone(),
            "failed" => run.failure.clone(),
            _ => None,
        })
        .or_else(|| goal.state_detail.clone());
    let mut conn = pool.acquire().await?;
    let blocks = ferryx_hub_work::store::shown_blocks(&mut conn, &goal.goal_id)
        .await
        .map_err(|error| HubError::message(error.to_string()))?;
    drop(conn);
    let mut entry = json!({
        "goalId": goal.goal_id,
        "projectId": goal.project_id,
        "title": goal.title,
        "runState": goal.run_state,
        "updatedAt": goal.updated_at,
        "reason": reason,
        "waitingOn": waiting_on,
        "tokens": tokens,
        "run": run.map(|run| json!({
            "attempt": run.attempt,
            "harnessId": run.harness_id,
            "accountId": run.account_id,
            "state": run.state,
        })),
    });
    if !blocks.is_empty() {
        entry["blocks"] = json!(blocks);
    }
    match entry {
        Value::Object(fields) => Ok(fields),
        _ => Err(HubError::message("a goal entry is not an object")),
    }
}

async fn parents(pool: &SqlitePool) -> Result<Vec<Value>> {
    let rows: Vec<GoalRow> = sqlx::query_as(
        "SELECT g.goal_id, g.project_id, l.title, g.run_state, g.state_detail, g.updated_at
         FROM supervisor_goals g JOIN lanes l ON l.key = g.lane_key
         WHERE g.goal_id IN (SELECT parent_goal_id FROM supervisor_goal_parts)
         ORDER BY g.run_state IN ('completed','cancelled'), g.updated_at DESC LIMIT ?",
    )
    .bind(MAX_PARENTS)
    .fetch_all(pool)
    .await?;
    let mut parents = Vec::with_capacity(rows.len());
    for row in rows {
        let parts: Vec<PartRow> = sqlx::query_as(
            "SELECT g.goal_id, g.project_id, l.title, g.run_state, g.state_detail, g.updated_at,
                    p.part_key, p.write_scope, p.role
             FROM supervisor_goal_parts p
             JOIN supervisor_goals g ON g.goal_id = p.child_goal_id
             JOIN lanes l ON l.key = g.lane_key
             WHERE p.parent_goal_id = ? ORDER BY p.position, p.part_key",
        )
        .bind(&row.goal_id)
        .fetch_all(pool)
        .await?;
        let mut parent = goal_entry(pool, row).await?;
        let mut entries = Vec::with_capacity(parts.len());
        for part in parts {
            let scope: Vec<String> = serde_json::from_str(&part.write_scope).map_err(|error| {
                HubError::message(format!(
                    "write scope of {} is unreadable: {error}",
                    part.part_key
                ))
            })?;
            let mut entry = goal_entry(pool, part.goal).await?;
            entry.insert("key".into(), json!(part.part_key));
            entry.insert("role".into(), json!(part.role));
            entry.insert("writeScope".into(), json!(scope));
            entries.push(Value::Object(entry));
        }
        parent.insert("parts".into(), Value::Array(entries));
        parents.push(Value::Object(parent));
    }
    Ok(parents)
}

async fn uncertain_reasons(pool: &SqlitePool) -> Result<HashMap<String, String>> {
    let goals: Vec<String> = sqlx::query_scalar(
        "SELECT goal_id FROM supervisor_goals WHERE run_state = 'delivery_uncertain'",
    )
    .fetch_all(pool)
    .await?;
    let mut reasons = HashMap::with_capacity(goals.len());
    for goal_id in goals {
        let work = super::work_apply::load(pool, &goal_id).await?;
        // Only a correction typed into a live run has texts before it.
        let steered = work.attempt().is_some_and(|attempt| {
            attempt.state == DispatchState::Uncertain && !attempt.earlier.is_empty()
        });
        let running = work.phase == Phase::Running && work.run.is_some();
        let words = if steered && (running || work.phase == Phase::Checking) {
            unconfirmed_correction_words(&goal_id, running)
        } else {
            uncertain_words(&goal_id)
        };
        reasons.insert(goal_id, words);
    }
    Ok(reasons)
}

/// Every delivery, split goal or not: the unfinished ones first, then the latest ended.
async fn deliveries(pool: &SqlitePool) -> Result<Vec<Value>> {
    let rows: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT d.goal_id, g.project_id, l.title
           FROM supervisor_deliveries d
           JOIN supervisor_goals g ON g.goal_id = d.goal_id
           JOIN lanes l ON l.key = g.lane_key
          ORDER BY d.state IN ('delivered','declined'), d.updated_at DESC LIMIT ?",
    )
    .bind(MAX_PARENTS)
    .fetch_all(pool)
    .await?;
    let uncertain = uncertain_reasons(pool).await?;
    let mut entries = Vec::with_capacity(rows.len());
    for (goal_id, project_id, title) in rows {
        if let Some(row) = goal_delivery::get_delivery(pool, &goal_id).await? {
            let mut entry = delivery_report::view_fields(&row);
            entry["goalId"] = json!(goal_id);
            entry["projectId"] = json!(project_id);
            entry["title"] = json!(title);
            if let Some(repair) = row.repair_goal_id.as_deref() {
                if let Some(words) = uncertain.get(repair) {
                    entry["reason"] = json!(words);
                }
            }
            entries.push(entry);
        }
    }
    Ok(entries)
}

/// The open backlog in start order, its settings and why nothing starts now. The stored work
/// stays out: it carries the whole instruction.
async fn backlog_view(pool: &SqlitePool, projects: &[(String, String)]) -> Result<Value> {
    let uncertain = uncertain_reasons(pool).await?;
    let items: Vec<Value> = backlog::list(pool, false)
        .await?
        .into_iter()
        .map(|item| {
            let project = projects
                .iter()
                .find(|(id, _)| *id == item.project_id)
                .map(|(_, name)| name);
            json!({
                "itemId": item.item_id,
                "title": item.title,
                "projectId": item.project_id,
                "projectName": project,
                "priority": item.priority,
                "state": item.state,
                "attempts": item.attempts,
                "reason": item.goal_id.as_deref()
                    .and_then(|goal| uncertain.get(goal))
                    .cloned()
                    .or(item.reason),
                "goalId": item.goal_id,
            })
        })
        .collect();
    Ok(json!({
        "items": items,
        "settings": backlog::settings(pool).await?,
        "blockedReason": backlog::start_block_reason(pool).await?,
    }))
}

/// Whether the core can take a turn: `none` (none configured), `running`, `fallback` (the core
/// cannot run and the fallback can) or `stopped`, with why the core cannot run. `status` is the
/// installed core's answer; `None` when this hub runs none.
fn live_core(
    settings: Option<&CoreSettings>,
    status: Option<std::result::Result<CoreStatus, String>>,
    harnesses: &[HarnessInfo],
) -> (&'static str, Option<String>) {
    if settings.is_none() {
        return ("none", None);
    }
    let status = match status {
        Some(Ok(status)) => status,
        Some(Err(error)) => return ("stopped", Some(error)),
        None => {
            return (
                "stopped",
                Some("the core is not running in this hub".to_owned()),
            )
        }
    };
    if status.available {
        return ("running", None);
    }
    let fallback_ready = status.fallback.is_some_and(|id| {
        let agent = pane_agent(&id);
        harnesses
            .iter()
            .any(|harness| harness.id == agent && harness.available)
    });
    let state = if fallback_ready {
        "fallback"
    } else {
        "stopped"
    };
    (state, status.reason)
}

/// The whole orchestration view (camelCase). `harnesses` is the agent host's answer, or why it
/// gave none.
pub async fn view(
    pool: &SqlitePool,
    harnesses: std::result::Result<Vec<HarnessInfo>, String>,
) -> Result<Value> {
    let (harnesses, harness_error) = match harnesses {
        Ok(harnesses) => (harnesses, None),
        Err(error) => (Vec::new(), Some(error)),
    };
    let limits: Vec<(String, String, i64)> = sqlx::query_as(
        "SELECT harness_id, account_id, max_running FROM supervisor_harness_limits
         ORDER BY harness_id, account_id",
    )
    .fetch_all(pool)
    .await?;
    let rules = autonomy_rules::list_rules(pool).await?;
    let projects: Vec<(String, String)> =
        sqlx::query_as("SELECT project_id, name FROM supervisor_projects ORDER BY name")
            .fetch_all(pool)
            .await?;
    let goal_limit = usage_limits::limit(pool, Scope::Goal).await?;
    let day_limit = usage_limits::limit(pool, Scope::Day).await?;
    let tokens_today = usage_limits::today(pool, Utc::now()).await?.known;
    let core = core_agent::load_settings(pool).await?.map(as_pane_agents);
    let status = match core_agent::installed() {
        Some(installed) => Some(
            installed
                .readiness()
                .await
                .map_err(|error| error.to_string()),
        ),
        None => None,
    };
    let (core_state, core_reason) = live_core(core.as_ref(), status, &harnesses);
    let stopped_at: Option<String> =
        sqlx::query_scalar("SELECT stopped_at FROM supervisor_stop WHERE id = 1")
            .fetch_optional(pool)
            .await?;
    let elsewhere =
        super::owner_commands::jobs_elsewhere(pool, &crate::cron_machine::current()).await?;
    let modes = goal_delivery::list_modes(pool).await?;
    let mut project_entries = Vec::with_capacity(projects.len());
    // The rule under "" is every project's; one with neither delivers locally.
    let mode_of = |id: &str| {
        modes
            .iter()
            .find(|rule| rule.project_id == id)
            .map(|rule| rule.mode)
    };
    for (id, name) in &projects {
        let own = mode_of(id);
        project_entries.push(json!({
            "projectId": id,
            "name": name,
            "deliveryMode": own.or_else(|| mode_of("")).unwrap_or(Mode::Local),
            "deliveryModeSet": own,
        }));
    }
    Ok(json!({
        "deliveryModes": modes.iter().map(|rule| json!({
            "projectId": rule.project_id, "mode": rule.mode,
        })).collect::<Vec<_>>(),
        "deliveries": deliveries(pool).await?,
        "backlog": backlog_view(pool, &projects).await?,
        "parents": parents(pool).await?,
        "harnesses": harnesses,
        "harnessError": harness_error,
        "core": {
            "core": core.as_ref().map(|settings| &settings.core.harness),
            "coreModel": core.as_ref().and_then(|settings| settings.core.model.as_ref()),
            "fallback": core.as_ref()
                .and_then(|settings| settings.fallback.as_ref())
                .map(|choice| &choice.harness),
            "fallbackModel": core.as_ref()
                .and_then(|settings| settings.fallback.as_ref())
                .and_then(|choice| choice.model.as_ref()),
            "state": core_state,
            "reason": core_reason,
        },
        "limits": limits.into_iter().map(|(harness, account, max)| json!({
            "harnessId": pane_agent(&harness), "accountId": account, "maxRunning": max,
        })).collect::<Vec<_>>(),
        "bins": core_agent::owner_bins(pool).await?.into_iter().map(|(harness, path)| json!({
            "harnessId": pane_agent(&harness), "path": path,
        })).collect::<Vec<_>>(),
        "projects": project_entries,
        "ruleActions": Action::ALL.map(Action::as_str),
        "rules": rules.iter().map(|rule| json!({
            "projectId": rule.project_id,
            "action": rule.action.as_str(),
            "decision": rule.decision.as_str(),
        })).collect::<Vec<_>>(),
        "usage": {
            "goalLimit": goal_limit,
            "dayLimit": day_limit,
            "tokensToday": tokens_today,
        },
        "stoppedAt": stopped_at,
        "jobsElsewhere": elsewhere,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ferryx_hub_work::model::{BlockKind, BlockRef, Phase};
    use ferryx_hub_work::testkit;

    fn harness(id: &str, available: bool) -> HarnessInfo {
        HarnessInfo {
            id: id.into(),
            available,
            permissions: vec!["read-only".into()],
            ..HarnessInfo::default()
        }
    }

    /// A goal admitted through the store and brought to the state whose name is `state`.
    async fn goal(pool: &SqlitePool, name: &str, state: &str) -> String {
        let goal_id = testkit::admit(pool, name).await.unwrap().goal_id;
        let blocks: &[(BlockKind, Option<BlockRef>)] = match state {
            "waiting_children" => &[(BlockKind::ChildGoal, None)],
            "ready" => &[],
            other => panic!("no fixture for {other}"),
        };
        testkit::put(pool, &goal_id, Phase::Queued, blocks)
            .await
            .unwrap();
        goal_id
    }

    async fn fixture() -> SqlitePool {
        let pool = crate::storage::memory().await.unwrap();
        let identity = crate::supervisor::ensure_identity(&pool, "owner")
            .await
            .unwrap();
        crate::supervisor::create_project(&pool, &identity.supervisor_id, "repo", "git:repo")
            .await
            .unwrap();
        pool
    }

    #[tokio::test]
    async fn an_unconfirmed_correction_of_a_running_goal_says_the_worker_still_runs() {
        use ferryx_hub_work::store::{self, Context};
        use ferryx_hub_work::{Attempt, Command, Work};

        async fn run(pool: &SqlitePool, goal_id: &str, command: Command) -> Work {
            let runtime = SupervisorRuntime::new();
            let context = Context {
                revocations: runtime.revocations(),
                now_ms: chrono::Utc::now().timestamp_millis(),
                delivery: None,
            };
            store::apply(pool, &context, goal_id, command)
                .await
                .unwrap();
            crate::supervisor::work_apply::load(pool, goal_id)
                .await
                .unwrap()
        }
        fn attempt(work: &Work) -> Attempt {
            let dispatch = work.attempt().unwrap();
            Attempt {
                request: dispatch.request,
                generation: dispatch.generation,
                run_id: dispatch.run_id.clone().unwrap(),
            }
        }

        let pool = fixture().await;
        let goal_id = &goal(&pool, "sv-steer", "ready").await;
        let claim = Command::Claim {
            run_id: "r1".into(),
            harness_id: "omo".into(),
            account_id: String::new(),
        };
        let claimed = run(&pool, goal_id, claim).await;
        let started = Command::Started {
            attempt: attempt(&claimed),
            session: "s".into(),
        };
        let running = run(&pool, goal_id, started).await;
        let correct = Command::Correct {
            revision: running.revision,
            text: "also the docs".into(),
        };
        run(&pool, goal_id, correct).await;
        let steer = Command::Steer {
            harness_can_steer: true,
        };
        let steering = run(&pool, goal_id, steer).await;
        let unknown = Command::SteerUnknown {
            attempt: attempt(&steering),
            code: "TIMEOUT".into(),
        };
        run(&pool, goal_id, unknown).await;

        let reasons = uncertain_reasons(&pool).await.unwrap();

        assert_eq!(
            reasons[goal_id],
            unconfirmed_correction_words(goal_id, true)
        );
    }

    #[tokio::test]
    async fn pane_turns_count_in_a_goal_s_tokens() {
        let pool = fixture().await;
        let parent = &goal(&pool, "sv-parent", "waiting_children").await;
        let child = &goal(&pool, "sv-child", "ready").await;
        sqlx::query(
            "INSERT INTO supervisor_goal_parts(child_goal_id, parent_goal_id, part_key, position, write_scope)
             VALUES(?, ?, 'api', 0, '[]')",
        )
        .bind(child)
        .bind(parent)
        .execute(&pool)
        .await
        .unwrap();
        usage_limits::record_turn(&pool, "m1", Some(child), "h", Some(40))
            .await
            .unwrap();
        let listed = parents(&pool).await.unwrap();
        assert_eq!(listed[0]["parts"][0]["tokens"], 40);
    }

    #[tokio::test]
    async fn lists_parts_under_their_parent_with_the_latest_run() {
        let pool = fixture().await;
        let parent = &goal(&pool, "sv-parent", "waiting_children").await;
        let child = &goal(&pool, "sv-child", "ready").await;
        sqlx::query(
            "INSERT INTO supervisor_goal_parts(child_goal_id, parent_goal_id, part_key, position, write_scope)
             VALUES(?, ?, 'api', 0, '[\"src\"]')",
        )
        .bind(child)
        .bind(parent)
        .execute(&pool)
        .await
        .unwrap();
        for (run, attempt, state, failure, queued) in [
            ("r1", 1, "failed", Some("boom"), None),
            ("r2", 2, "queued", None, Some("limit reached")),
        ] {
            sqlx::query(
                "INSERT INTO supervisor_goal_runs(run_id, goal_id, attempt, harness_id, state, failure, queued_reason, created_at)
                 VALUES(?, ?, ?, 'h1', ?, ?, ?, '2026-01-01T00:00:00Z')",
            )
            .bind(run)
            .bind(child)
            .bind(attempt)
            .bind(state)
            .bind(failure)
            .bind(queued)
            .execute(&pool)
            .await
            .unwrap();
        }

        let answer = view(&pool, Err("no host".into())).await.unwrap();

        let part = &answer["parents"][0]["parts"][0];
        assert_eq!(answer["parents"].as_array().unwrap().len(), 1);
        assert_eq!(part["key"], "api");
        assert_eq!(part["run"]["attempt"], 2);
        assert_eq!(part["reason"], "limit reached");
        assert_eq!(part["writeScope"], json!(["src"]));
        assert_eq!(answer["harnesses"], json!([]));
        assert_eq!(answer["harnessError"], "no host");
    }

    #[tokio::test]
    async fn saves_and_removes_owner_settings() {
        let pool = fixture().await;
        let harnesses = [harness("a", true), harness("b", false)];
        let change = |value: Value| serde_json::from_value::<OwnerChange>(value).unwrap();
        for value in [
            json!({"op": "setCore", "core": "a"}),
            json!({"op": "setLimit", "harnessId": "a", "maxRunning": 2}),
            json!({"op": "setRule", "action": "merge", "decision": "deny"}),
            json!({"op": "setUsageLimit", "scope": "day", "maxTokens": 10}),
        ] {
            apply(&pool, &SupervisorRuntime::new(), change(value), &harnesses)
                .await
                .unwrap();
        }
        let answer = view(&pool, Ok(harnesses.to_vec())).await.unwrap();
        assert_eq!(answer["core"]["core"], "a");
        assert_eq!(answer["limits"][0]["maxRunning"], 2);
        assert_eq!(answer["rules"][0]["decision"], "deny");
        assert_eq!(answer["usage"]["dayLimit"], 10);

        for value in [
            json!({"op": "setLimit", "harnessId": "a"}),
            json!({"op": "setRule", "action": "merge"}),
            json!({"op": "setUsageLimit", "scope": "day"}),
        ] {
            apply(&pool, &SupervisorRuntime::new(), change(value), &harnesses)
                .await
                .unwrap();
        }
        let answer = view(&pool, Ok(harnesses.to_vec())).await.unwrap();
        assert_eq!(answer["limits"], json!([]));
        assert_eq!(answer["rules"], json!([]));
        assert_eq!(answer["usage"]["dayLimit"], Value::Null);
    }

    /// A limit and a core saved under the earlier host's harness ids show as the pane agents that
    /// run, and the owner changes them under those ids.
    #[tokio::test]
    async fn earlier_harness_ids_show_and_change_as_the_pane_agent() {
        let pool = fixture().await;
        let harnesses = [harness("claude", true), harness("maho", true)];
        sqlx::query(
            "INSERT INTO supervisor_harness_limits(harness_id, account_id, max_running)
             VALUES('claude-acp', '', 3)",
        )
        .execute(&pool)
        .await
        .unwrap();
        core_agent::save_settings(
            &pool,
            &CoreSettings {
                core: CoreChoice {
                    harness: "omo-compatible".into(),
                    model: None,
                },
                fallback: None,
            },
        )
        .await
        .unwrap();
        let answer = view(&pool, Ok(harnesses.to_vec())).await.unwrap();
        assert_eq!(answer["limits"][0]["harnessId"], "claude");
        assert_eq!(answer["core"]["core"], "maho");
        let change = |value: Value| serde_json::from_value::<OwnerChange>(value).unwrap();
        apply(
            &pool,
            &SupervisorRuntime::new(),
            change(json!({"op": "setLimit", "harnessId": "claude", "maxRunning": 1})),
            &harnesses,
        )
        .await
        .unwrap();
        let answer = view(&pool, Ok(harnesses.to_vec())).await.unwrap();
        assert_eq!(
            answer["limits"],
            json!([{"harnessId": "claude", "accountId": "", "maxRunning": 1}])
        );
        apply(
            &pool,
            &SupervisorRuntime::new(),
            change(json!({"op": "setLimit", "harnessId": "claude"})),
            &harnesses,
        )
        .await
        .unwrap();
        let answer = view(&pool, Ok(harnesses.to_vec())).await.unwrap();
        assert_eq!(answer["limits"], json!([]));
    }

    #[tokio::test]
    async fn the_owner_s_program_is_a_file_here_and_clearing_it_leaves_none() {
        let pool = fixture().await;
        let core = "omo-compatible";
        let harnesses = [harness("a", false), harness(core, true)];
        let set = |harness: &str, path: Option<&str>| OwnerChange::Bin {
            harness_id: harness.into(),
            path: path.map(Into::into),
        };
        let program = std::env::current_exe().unwrap();
        let program = program.to_str().unwrap();
        for refused in [
            set("x", Some(program)),
            set("a", Some("agent")),
            set("a", Some("/gone/agent")),
        ] {
            assert!(apply(&pool, &SupervisorRuntime::new(), refused, &harnesses)
                .await
                .is_err());
        }
        for id in ["a", core] {
            apply(
                &pool,
                &SupervisorRuntime::new(),
                set(id, Some(program)),
                &harnesses,
            )
            .await
            .unwrap();
        }
        let answer = view(&pool, Ok(harnesses.to_vec())).await.unwrap();
        assert_eq!(
            answer["bins"][0],
            json!({"harnessId": "a", "path": program})
        );
        for id in ["a", core] {
            apply(&pool, &SupervisorRuntime::new(), set(id, None), &harnesses)
                .await
                .unwrap();
        }
        let answer = view(&pool, Ok(harnesses.to_vec())).await.unwrap();
        assert_eq!(answer["bins"], json!([]));
    }

    #[tokio::test]
    async fn refuses_a_core_that_is_unregistered_unavailable_or_its_own_fallback() {
        let pool = fixture().await;
        let harnesses = [harness("a", true), harness("b", false)];
        for (core, fallback) in [
            (None, None),
            (Some("x"), None),
            (Some("b"), None),
            (Some("a"), Some("a")),
        ] {
            let change = OwnerChange::Core {
                core: core.map(Into::into),
                core_model: None,
                fallback: fallback.map(Into::into),
                fallback_model: None,
            };
            assert!(apply(&pool, &SupervisorRuntime::new(), change, &harnesses)
                .await
                .is_err());
        }
        assert_eq!(core_agent::load_settings(&pool).await.unwrap(), None);
    }

    #[tokio::test]
    async fn saves_the_models_and_drops_a_blank_one() {
        let pool = fixture().await;
        let harnesses = [harness("claude", true), harness("b", true)];
        let change = serde_json::from_value::<OwnerChange>(json!({
            "op": "setCore", "core": "claude", "coreModel": " m1 ", "fallback": "b", "fallbackModel": " ",
        }))
        .unwrap();
        apply(&pool, &SupervisorRuntime::new(), change, &harnesses)
            .await
            .unwrap();

        let saved = core_agent::load_settings(&pool).await.unwrap().unwrap();
        assert_eq!(saved.core.model.as_deref(), Some("m1"));
        assert_eq!(saved.fallback.unwrap().model, None);
    }

    /// M-3: a model on an agent Ferryx cannot start on a model is refused when it is chosen, with
    /// the reason, and nothing is saved. On the old code it was saved and the fallback failed at
    /// launch with PANE_LAUNCH_CHOICE_UNSUPPORTED.
    #[tokio::test]
    async fn a_model_the_agent_cannot_be_started_on_is_refused_when_chosen() {
        let pool = fixture().await;
        let harnesses = [harness("claude", true), harness("b", true)];
        let change = serde_json::from_value::<OwnerChange>(json!({
            "op": "setCore", "core": "claude", "fallback": "b", "fallbackModel": "m2",
        }))
        .unwrap();
        let refused = apply(&pool, &SupervisorRuntime::new(), change, &harnesses)
            .await
            .unwrap_err()
            .to_string();
        assert!(
            refused.contains("cannot be started on the model m2"),
            "{refused}"
        );
        assert_eq!(core_agent::load_settings(&pool).await.unwrap(), None);
    }

    /// An owner with one project checked out on this computer, and that project's id.
    async fn backlog_fixture() -> (SqlitePool, String) {
        let pool = crate::storage::memory().await.unwrap();
        let identity = crate::supervisor::ensure_identity(&pool, "desktop:owner")
            .await
            .unwrap();
        let project = crate::supervisor::create_project(
            &pool,
            &identity.supervisor_id,
            "repo",
            "github.com/example/repo",
        )
        .await
        .unwrap();
        crate::supervisor::bind_project_host(
            &pool,
            &project.project_id,
            crate::agent_control::LOCAL_HOST_ID,
            "/tmp/repo/.git",
        )
        .await
        .unwrap();
        (pool, project.project_id)
    }

    async fn queued(pool: &SqlitePool, project_id: &str, title: &str) -> String {
        let work = ferryx_hub_proto::supervisor::SubmitWork {
            project_id: Some(project_id.to_owned()),
            host_id: None,
            kind: None,
            title: title.into(),
            instruction: "the full work text".into(),
            requirements: vec![crate::goals::contract::RequirementSpec {
                id: "R1".into(),
                text: "Tests pass".into(),
                verifier: "cargo test".into(),
            }],
            cwd: None,
            operations: Vec::new(),
            turn_limit: None,
        };
        backlog::add(pool, &work, 2, None).await.unwrap().item_id
    }

    async fn owner_change(pool: &SqlitePool, rt: &SupervisorRuntime, value: Value) -> Result<()> {
        apply(pool, rt, serde_json::from_value(value).unwrap(), &[]).await
    }

    async fn woken(rt: &SupervisorRuntime) {
        let wake = rt.dispatch_wake();
        tokio::time::timeout(std::time::Duration::from_secs(5), wake.notified())
            .await
            .expect("the dispatcher was not woken");
    }

    #[tokio::test]
    async fn the_resume_backlog_command_wakes_the_dispatcher() {
        let _serial = crate::supervisor::runtime::CURRENT_TESTS.lock().await;
        let (pool, _) = backlog_fixture().await;
        backlog::set_paused(&pool, true).await.unwrap();
        let rt = SupervisorRuntime::new();
        SupervisorRuntime::install_current(&rt);

        owner_commands::handle(&pool, "resume backlog")
            .await
            .unwrap();
        woken(&rt).await;

        SupervisorRuntime::clear_current(rt.id());
        assert!(!backlog::settings(&pool).await.unwrap().paused);
    }

    #[tokio::test]
    async fn shows_the_open_backlog_in_start_order_without_the_work_text() {
        let (pool, project) = backlog_fixture().await;
        let rt = SupervisorRuntime::new();
        let empty = view(&pool, Ok(Vec::new())).await.unwrap();
        assert_eq!(
            empty["backlog"],
            json!({
                "items": [],
                "settings": {"maxOpen": 2, "paused": false},
                "blockedReason": null,
            })
        );
        let first = queued(&pool, &project, "first").await;
        let urgent = queued(&pool, &project, "urgent").await;

        owner_change(
            &pool,
            &rt,
            json!({"op": "setBacklogPriority", "itemId": urgent, "priority": 0}),
        )
        .await
        .unwrap();
        woken(&rt).await;
        owner_change(&pool, &rt, json!({"op": "setBacklogLimit", "maxOpen": 4}))
            .await
            .unwrap();
        woken(&rt).await;
        owner_change(
            &pool,
            &rt,
            json!({"op": "setBacklogPaused", "paused": true}),
        )
        .await
        .unwrap();

        let answer = view(&pool, Ok(Vec::new())).await.unwrap();
        let shown = &answer["backlog"];
        assert_eq!(
            shown["items"][0],
            json!({
                "itemId": urgent,
                "title": "urgent",
                "projectId": project,
                "projectName": "repo",
                "priority": 0,
                "state": "queued",
                "attempts": 0,
                "reason": null,
                "goalId": null,
            })
        );
        assert_eq!(shown["items"][1]["itemId"], json!(first));
        assert_eq!(shown["settings"], json!({"maxOpen": 4, "paused": true}));
        assert!(shown["blockedReason"].is_string());

        owner_change(
            &pool,
            &rt,
            json!({"op": "setBacklogPaused", "paused": false}),
        )
        .await
        .unwrap();
        woken(&rt).await;
        let answer = view(&pool, Ok(Vec::new())).await.unwrap();
        assert_eq!(answer["backlog"]["blockedReason"], Value::Null);
    }

    #[tokio::test]
    async fn the_owner_answers_a_question_and_cancels_a_started_item_with_its_goal() {
        let (pool, project) = backlog_fixture().await;
        let rt = SupervisorRuntime::new();
        let item = queued(&pool, &project, "task").await;
        sqlx::query(
            "UPDATE supervisor_backlog SET state = 'question', attempts = 2 WHERE item_id = ?",
        )
        .bind(&item)
        .execute(&pool)
        .await
        .unwrap();

        owner_change(
            &pool,
            &rt,
            json!({"op": "answerBacklogItem", "itemId": item, "text": " use port 8080 "}),
        )
        .await
        .unwrap();
        woken(&rt).await;
        let answered = backlog::get(&pool, &item).await.unwrap().unwrap();
        assert_eq!(answered.state, State::Queued);
        assert_eq!(answered.attempts, 0);
        assert!(answered
            .work
            .instruction
            .ends_with("Owner answer: use port 8080"));

        crate::supervisor::backlog_start::tick(&pool, &rt)
            .await
            .unwrap();
        let goal_id = backlog::get(&pool, &item)
            .await
            .unwrap()
            .unwrap()
            .goal_id
            .unwrap();
        owner_change(
            &pool,
            &rt,
            json!({"op": "cancelBacklogItem", "itemId": item}),
        )
        .await
        .unwrap();
        woken(&rt).await;

        let cancelled = backlog::get(&pool, &item).await.unwrap().unwrap();
        assert_eq!(cancelled.state, State::Cancelled);
        let run_state: String =
            sqlx::query_scalar("SELECT run_state FROM supervisor_goals WHERE goal_id = ?")
                .bind(&goal_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(run_state, "cancelled");
        let answer = view(&pool, Ok(Vec::new())).await.unwrap();
        assert_eq!(answer["backlog"]["items"], json!([]));
    }

    #[tokio::test]
    async fn refuses_backlog_changes_with_a_reason_and_writes_nothing() {
        let (pool, project) = backlog_fixture().await;
        let rt = SupervisorRuntime::new();
        let open = queued(&pool, &project, "open").await;
        let closed = queued(&pool, &project, "closed").await;
        owner_change(
            &pool,
            &rt,
            json!({"op": "cancelBacklogItem", "itemId": closed}),
        )
        .await
        .unwrap();
        let asking = queued(&pool, &project, "asking").await;
        sqlx::query("UPDATE supervisor_backlog SET state = 'question' WHERE item_id = ?")
            .bind(&asking)
            .execute(&pool)
            .await
            .unwrap();
        let before = backlog::list(&pool, true).await.unwrap();

        let mut refused = vec![
            json!({"op": "setBacklogPriority", "itemId": open, "priority": 4}),
            json!({"op": "answerBacklogItem", "itemId": open, "text": "yes"}),
            json!({"op": "answerBacklogItem", "itemId": asking, "text": "  "}),
            json!({"op": "setBacklogLimit", "maxOpen": 0}),
        ];
        for item in ["missing", closed.as_str()] {
            refused.extend([
                json!({"op": "setBacklogPriority", "itemId": item, "priority": 1}),
                json!({"op": "cancelBacklogItem", "itemId": item}),
                json!({"op": "answerBacklogItem", "itemId": item, "text": "yes"}),
            ]);
        }
        for value in refused {
            let error = owner_change(&pool, &rt, value.clone()).await.unwrap_err();
            assert!(
                matches!(&error, HubError::Config(reason) if !reason.is_empty()),
                "{value}: {error}"
            );
        }

        assert_eq!(backlog::list(&pool, true).await.unwrap(), before);
        assert_eq!(backlog::settings(&pool).await.unwrap().max_open, 2);
    }

    #[test]
    fn reports_the_live_core_state() {
        let choice = |id: &str| CoreChoice {
            harness: id.into(),
            model: None,
        };
        let settings = CoreSettings {
            core: choice("a"),
            fallback: Some(choice("b")),
        };
        let status = |available: bool| {
            Some(Ok(CoreStatus {
                harness: Some("a".into()),
                available,
                reason: (!available).then(|| "down".to_owned()),
                fallback: Some("b".into()),
            }))
        };
        let ready = [harness("b", true)];

        assert_eq!(live_core(None, None, &ready), ("none", None));
        assert_eq!(
            live_core(Some(&settings), status(true), &ready),
            ("running", None)
        );
        assert_eq!(
            live_core(Some(&settings), status(false), &ready),
            ("fallback", Some("down".into()))
        );
        assert_eq!(
            live_core(Some(&settings), status(false), &[]),
            ("stopped", Some("down".into()))
        );
        assert_eq!(live_core(Some(&settings), None, &ready).0, "stopped");
    }
}
