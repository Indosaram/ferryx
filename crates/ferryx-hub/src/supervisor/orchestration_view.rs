//! What the owner sees and sets about orchestrated work: parent goals with their parts, the
//! registered harnesses, the core choice, limits, autonomy rules, usage limits and the stop.
//!
//! Harnesses come only from the running agent host; nothing here names one.

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sqlx::SqlitePool;

use super::orchestration::HarnessInfo;
use crate::error::{HubError, Result};
use crate::storage::now_rfc3339;

/// The `hub_meta` key of the core choice.
pub const CORE_KEY: &str = "supervisor_core";

/// Actions an autonomy rule covers (migration 0945).
pub const RULE_ACTIONS: [&str; 6] = ["push_branch", "open_pr", "merge", "deploy", "delete", "spend"];

/// Parent goals listed: open ones first, then the latest ended ones.
const MAX_PARENTS: i64 = 30;

/// The harness that runs the bot, and the one it may fall back to. Unset means the hub's default.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CoreChoice {
    #[serde(default)]
    pub core: Option<String>,
    #[serde(default)]
    pub fallback: Option<String>,
}

/// One owner setting change. `None` in a value field removes the row.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(tag = "op")]
pub enum OwnerChange {
    #[serde(rename = "setCore")]
    Core {
        #[serde(default)]
        core: Option<String>,
        #[serde(default)]
        fallback: Option<String>,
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
}

/// The stored core choice.
pub async fn core_choice(pool: &SqlitePool) -> Result<CoreChoice> {
    let stored: Option<String> = sqlx::query_scalar("SELECT value FROM hub_meta WHERE key = ?1")
        .bind(CORE_KEY)
        .fetch_optional(pool)
        .await?;
    match stored {
        None => Ok(CoreChoice::default()),
        Some(text) => serde_json::from_str(&text)
            .map_err(|error| HubError::message(format!("core choice is unreadable: {error}"))),
    }
}

fn registered<'a>(harnesses: &'a [HarnessInfo], id: &str) -> Result<&'a HarnessInfo> {
    harnesses
        .iter()
        .find(|harness| harness.id == id)
        .ok_or_else(|| HubError::config(format!("harness {id} is not registered")))
}

/// Saves one owner setting. A harness must be one the host reports; a new core choice must also
/// be available.
pub async fn apply(pool: &SqlitePool, change: OwnerChange, harnesses: &[HarnessInfo]) -> Result<()> {
    match change {
        OwnerChange::Core { core, fallback } => {
            let before = core_choice(pool).await?;
            for (next, previous) in [(&core, &before.core), (&fallback, &before.fallback)] {
                let Some(id) = next.as_deref().filter(|_| next != previous) else {
                    continue;
                };
                let harness = registered(harnesses, id)?;
                if !harness.available {
                    return Err(HubError::config(format!("harness {id} is not available")));
                }
            }
            if fallback.is_some() && fallback == core {
                return Err(HubError::config("the fallback core must differ from the core"));
            }
            let text = serde_json::to_string(&CoreChoice { core, fallback })
                .map_err(|error| HubError::message(error.to_string()))?;
            sqlx::query(
                "INSERT INTO hub_meta(key, value) VALUES(?1, ?2)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            )
            .bind(CORE_KEY)
            .bind(text)
            .execute(pool)
            .await?;
        }
        OwnerChange::Limit {
            harness_id,
            account_id,
            max_running,
        } => match max_running {
            None => {
                sqlx::query(
                    "DELETE FROM supervisor_harness_limits WHERE harness_id = ? AND account_id = ?",
                )
                .bind(&harness_id)
                .bind(&account_id)
                .execute(pool)
                .await?;
            }
            Some(0) => return Err(HubError::config("a limit must be at least 1")),
            Some(max) => {
                registered(harnesses, &harness_id)?;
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
        OwnerChange::Rule {
            project_id,
            action,
            decision,
        } => {
            if !RULE_ACTIONS.contains(&action.as_str()) {
                return Err(HubError::config(format!("unknown action {action}")));
            }
            match decision.as_deref() {
                None => {
                    sqlx::query(
                        "DELETE FROM supervisor_autonomy_rules WHERE project_id = ? AND action = ?",
                    )
                    .bind(&project_id)
                    .bind(&action)
                    .execute(pool)
                    .await?;
                }
                Some(decision @ ("allow" | "ask" | "deny")) => {
                    if !project_id.is_empty() {
                        let known: Option<i64> = sqlx::query_scalar(
                            "SELECT 1 FROM supervisor_projects WHERE project_id = ?",
                        )
                        .bind(&project_id)
                        .fetch_optional(pool)
                        .await?;
                        if known.is_none() {
                            return Err(HubError::config(format!("unknown project {project_id}")));
                        }
                    }
                    sqlx::query(
                        "INSERT INTO supervisor_autonomy_rules(project_id, action, decision, updated_at)
                         VALUES(?, ?, ?, ?)
                         ON CONFLICT(project_id, action)
                         DO UPDATE SET decision = excluded.decision, updated_at = excluded.updated_at",
                    )
                    .bind(&project_id)
                    .bind(&action)
                    .bind(decision)
                    .bind(now_rfc3339())
                    .execute(pool)
                    .await?;
                }
                Some(other) => {
                    return Err(HubError::config(format!("unknown decision {other}")));
                }
            }
        }
        OwnerChange::UsageLimit { scope, max_tokens } => {
            if scope != "goal" && scope != "day" {
                return Err(HubError::config(format!("unknown usage scope {scope}")));
            }
            match max_tokens {
                None => {
                    sqlx::query("DELETE FROM supervisor_usage_limits WHERE scope = ?")
                        .bind(&scope)
                        .execute(pool)
                        .await?;
                }
                Some(max) => {
                    let max = i64::try_from(max)
                        .ok()
                        .filter(|max| *max > 0)
                        .ok_or_else(|| HubError::config("a usage limit must be a positive number"))?;
                    sqlx::query(
                        "INSERT INTO supervisor_usage_limits(scope, max_tokens) VALUES(?, ?)
                         ON CONFLICT(scope) DO UPDATE SET max_tokens = excluded.max_tokens",
                    )
                    .bind(&scope)
                    .bind(max)
                    .execute(pool)
                    .await?;
                }
            }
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
    let tokens: i64 = sqlx::query_scalar(
        "SELECT COALESCE(SUM(u.tokens), 0) FROM supervisor_run_usage u
         JOIN supervisor_goal_runs r ON r.run_id = u.run_id WHERE r.goal_id = ?",
    )
    .bind(&goal.goal_id)
    .fetch_one(pool)
    .await?;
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
    let entry = json!({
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
                HubError::message(format!("write scope of {} is unreadable: {error}", part.part_key))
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
    let rules: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT project_id, action, decision FROM supervisor_autonomy_rules
         ORDER BY project_id, action",
    )
    .fetch_all(pool)
    .await?;
    let projects: Vec<(String, String)> =
        sqlx::query_as("SELECT project_id, name FROM supervisor_projects ORDER BY name")
            .fetch_all(pool)
            .await?;
    let usage_limits: Vec<(String, i64)> =
        sqlx::query_as("SELECT scope, max_tokens FROM supervisor_usage_limits")
            .fetch_all(pool)
            .await?;
    let tokens_today: i64 = sqlx::query_scalar(
        "SELECT COALESCE(SUM(tokens), 0) FROM supervisor_run_usage
         WHERE julianday(updated_at) >= julianday('now', 'start of day')",
    )
    .fetch_one(pool)
    .await?;
    let stopped_at: Option<String> =
        sqlx::query_scalar("SELECT stopped_at FROM supervisor_stop WHERE id = 1")
            .fetch_optional(pool)
            .await?;
    let limit_of = |scope: &str| {
        usage_limits
            .iter()
            .find(|(name, _)| name == scope)
            .map(|(_, max)| *max)
    };
    Ok(json!({
        "parents": parents(pool).await?,
        "harnesses": harnesses,
        "harnessError": harness_error,
        "core": core_choice(pool).await?,
        "limits": limits.into_iter().map(|(harness, account, max)| json!({
            "harnessId": harness, "accountId": account, "maxRunning": max,
        })).collect::<Vec<_>>(),
        "projects": projects.into_iter().map(|(id, name)| json!({
            "projectId": id, "name": name,
        })).collect::<Vec<_>>(),
        "ruleActions": RULE_ACTIONS,
        "rules": rules.into_iter().map(|(project, action, decision)| json!({
            "projectId": project, "action": action, "decision": decision,
        })).collect::<Vec<_>>(),
        "usage": {
            "goalLimit": limit_of("goal"),
            "dayLimit": limit_of("day"),
            "tokensToday": tokens_today,
        },
        "stoppedAt": stopped_at,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn harness(id: &str, available: bool) -> HarnessInfo {
        HarnessInfo {
            id: id.into(),
            available,
            ..HarnessInfo::default()
        }
    }

    async fn goal(pool: &SqlitePool, goal_id: &str, lane: &str, state: &str) {
        sqlx::query(
            "INSERT INTO lanes(key, title, lead_session_key, cwd, session_key, status, done_signals, last_activity_at)
             VALUES(?, ?, 'lead', '/w', 's', 'working', '[]', '2026-01-01T00:00:00Z')",
        )
        .bind(lane)
        .bind(lane)
        .execute(pool)
        .await
        .unwrap();
        sqlx::query("INSERT INTO lane_goal(lane_key, updated_at) VALUES(?, '2026-01-01T00:00:00Z')")
            .bind(lane)
            .execute(pool)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO supervisor_goals(goal_id, supervisor_id, project_id, lane_key, owner_principal, run_state, created_at, updated_at)
             SELECT ?, i.supervisor_id, p.project_id, ?, i.owner_principal, ?, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'
             FROM supervisor_identity i JOIN supervisor_projects p ON p.supervisor_id = i.supervisor_id",
        )
        .bind(goal_id)
        .bind(lane)
        .bind(state)
        .execute(pool)
        .await
        .unwrap();
    }

    async fn fixture() -> SqlitePool {
        let pool = crate::storage::memory().await.unwrap();
        let identity = crate::supervisor::ensure_identity(&pool, "owner").await.unwrap();
        crate::supervisor::create_project(&pool, &identity.supervisor_id, "repo", "git:repo")
            .await
            .unwrap();
        pool
    }

    #[tokio::test]
    async fn lists_parts_under_their_parent_with_the_latest_run() {
        let pool = fixture().await;
        let parent = "00000000-0000-0000-0000-000000000001";
        let child = "00000000-0000-0000-0000-000000000002";
        goal(&pool, parent, "sv-parent", "waiting_children").await;
        goal(&pool, child, "sv-child", "ready").await;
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
            apply(&pool, change(value), &harnesses).await.unwrap();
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
            apply(&pool, change(value), &harnesses).await.unwrap();
        }
        let answer = view(&pool, Ok(harnesses.to_vec())).await.unwrap();
        assert_eq!(answer["limits"], json!([]));
        assert_eq!(answer["rules"], json!([]));
        assert_eq!(answer["usage"]["dayLimit"], Value::Null);
    }

    #[tokio::test]
    async fn refuses_a_core_that_is_unregistered_unavailable_or_its_own_fallback() {
        let pool = fixture().await;
        let harnesses = [harness("a", true), harness("b", false)];
        for (core, fallback) in [(Some("x"), None), (Some("b"), None), (Some("a"), Some("a"))] {
            let change = OwnerChange::Core {
                core: core.map(Into::into),
                fallback: fallback.map(Into::into),
            };
            assert!(apply(&pool, change, &harnesses).await.is_err());
        }
        assert_eq!(core_choice(&pool).await.unwrap(), CoreChoice::default());
    }
}
