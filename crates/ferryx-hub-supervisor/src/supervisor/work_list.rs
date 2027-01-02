//! The panel's work list (plan todo 16): every supervisor goal the owner should see and what
//! done means for it. Reads the goal, lane, request and requirement tables; writes nothing.
use std::collections::HashMap;
use std::str::FromStr;

use async_trait::async_trait;
use sqlx::SqlitePool;

use super::panel_contract::{WorkItem, WorkOrigin, WorkSource};
use super::RunState;
use crate::error::{HubError, Result};

/// Title prefix of a goal the hub opened to fix a cron job ([`crate::cron_remediate::open_goal`]).
pub const CRON_TITLE_PREFIX: &str = "Fix cron ";

const DAY_MS: i64 = 24 * 60 * 60 * 1000;

/// Goals whose lane is open (the lane's status is the lifecycle authority), or that were updated
/// on or after a coarse day bound: the exact `since_ms` cut is applied after the timestamps are
/// parsed, so any UTC offset passes.
const LISTED: &str = "l.status NOT IN ('verified_done','closed','failed') OR g.updated_at >= ?";

/// [`WorkSource`] over the hub's SQLite pool.
#[derive(Clone)]
pub struct SqliteWorkList {
    pool: SqlitePool,
}

impl SqliteWorkList {
    pub fn new(pool: SqlitePool) -> Self {
        Self { pool }
    }
}

/// Who a goal is for, from its request's `source_adapter`: the hub's own (`system`) goal is a
/// cron fix when its title says so; anything an owner channel admitted is the owner's.
pub fn origin_of(source_adapter: Option<&str>, title: &str) -> WorkOrigin {
    match source_adapter {
        Some("system") if title.starts_with(CRON_TITLE_PREFIX) => WorkOrigin::Cron,
        Some("system") => WorkOrigin::System,
        _ => WorkOrigin::Owner,
    }
}

type GoalRow = (
    String,
    String,
    String,
    String,
    Option<String>,
    String,
    Option<String>,
);

#[async_trait]
impl WorkSource for SqliteWorkList {
    async fn list(&self, since_ms: i64) -> Result<Vec<WorkItem>> {
        let day_floor = chrono::DateTime::from_timestamp_millis(since_ms - DAY_MS)
            .map(|at| at.format("%Y-%m-%d").to_string())
            .unwrap_or_default();
        let goals: Vec<GoalRow> = sqlx::query_as(&format!(
            "SELECT g.goal_id, g.lane_key, l.title, g.run_state, g.state_detail, g.updated_at,
                    (SELECT r.source_adapter FROM supervisor_requests r
                      WHERE r.goal_id = g.goal_id ORDER BY r.id LIMIT 1)
               FROM supervisor_goals g JOIN lanes l ON l.key = g.lane_key
              WHERE {LISTED}"
        ))
        .bind(&day_floor)
        .fetch_all(&self.pool)
        .await?;
        let requirements: Vec<(String, String)> = sqlx::query_as(&format!(
            "SELECT q.lane_key, q.text FROM lane_goal_requirements q
               JOIN supervisor_goals g ON g.lane_key = q.lane_key
               JOIN lanes l ON l.key = g.lane_key
              WHERE {LISTED}
              ORDER BY q.rowid"
        ))
        .bind(&day_floor)
        .fetch_all(&self.pool)
        .await?;
        let mut done_means: HashMap<String, Vec<String>> = HashMap::new();
        for (lane_key, text) in requirements {
            done_means.entry(lane_key).or_default().push(text);
        }
        let mut conn = self.pool.acquire().await?;
        let mut work = Vec::with_capacity(goals.len());
        for (goal_id, lane_key, title, run_state, detail, updated_at, source_adapter) in goals {
            let run_state = RunState::from_str(&run_state)?;
            let updated_at_ms = chrono::DateTime::parse_from_rfc3339(&updated_at)
                .map_err(|error| {
                    HubError::message(format!("goal {goal_id} updated_at {updated_at}: {error}"))
                })?
                .timestamp_millis();
            if run_state.is_terminal() && updated_at_ms < since_ms {
                continue;
            }
            let blocks = ferryx_hub_work::store::shown_blocks(&mut conn, &goal_id)
                .await
                .map_err(|error| HubError::message(error.to_string()))?;
            work.push(WorkItem {
                blocks,
                origin: origin_of(source_adapter.as_deref(), &title),
                done_means: done_means.remove(&lane_key).unwrap_or_default(),
                goal_id,
                title,
                run_state,
                detail,
                updated_at_ms,
            });
        }
        work.sort_by(|a, b| {
            b.updated_at_ms
                .cmp(&a.updated_at_ms)
                .then_with(|| a.goal_id.cmp(&b.goal_id))
        });
        Ok(work)
    }
}
