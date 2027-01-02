//! Owner lane actions for an external tracker (`/api/agent/lanes`): send / object / close /
//! reopen, and the lane's brief text.
use sqlx::SqlitePool;

use crate::error::{HubError, Result};
use crate::storage::now_rfc3339;

/// The brief file text an external tracker shows for a lane: the first 20 KiB, lossy UTF-8;
/// empty when there is no file or it cannot be read.
pub async fn read_brief_content(brief_path: &str) -> String {
    if brief_path.is_empty() {
        return String::new();
    }
    match tokio::fs::read(brief_path).await {
        Ok(bytes) => {
            let limit = bytes.len().min(20 * 1024);
            String::from_utf8_lossy(&bytes[..limit]).into_owned()
        }
        Err(_) => String::new(),
    }
}

pub async fn migrate_legacy_file_only_lanes(pool: &SqlitePool) -> Result<u64> {
    let lanes: Vec<(String, String, String, String)> = sqlx::query_as(
        "SELECT key, status, lead_session_key, done_signals FROM lanes
         WHERE status NOT IN ('verified_done','closed','failed') AND key NOT LIKE 'cron-fix-%'",
    )
    .fetch_all(pool)
    .await?;
    let mut blocked = 0;
    for (key, status, lead, stored) in lanes {
        let parsed = serde_json::from_str::<Vec<crate::lanes::signals::DoneSignal>>(&stored)
            .or_else(|_| crate::lanes::signals::parse_signals(&stored));
        if !parsed.is_ok_and(|signals| {
            !signals.is_empty()
                && signals
                    .iter()
                    .all(|signal| matches!(signal, crate::lanes::signals::DoneSignal::File { .. }))
        }) {
            continue;
        }
        let transitioned = if status == "blocked" {
            true
        } else {
            crate::lanes::state::transition_unless_supervised(
                pool,
                &key,
                crate::lanes::state::LaneStatus::Blocked,
                Some("needs a verifiable done check"),
            )
            .await
            .map_err(|error| crate::error::HubError::message(error.to_string()))?
        };
        if transitioned {
            let exists: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM lane_events WHERE lane_key = ? AND kind = 'legacy_file_only_done_check')")
                .bind(&key).fetch_one(pool).await?;
            if !exists {
                crate::lanes::dispatch::enqueue(
                    pool,
                    &key,
                    &lead,
                    "legacy_file_only_done_check",
                    "Lane blocked: needs a verifiable done check",
                )
                .await?;
            }
            blocked += 1;
        }
    }
    Ok(blocked)
}

/// True for the actions that act on the lane: send, object, close and reopen.
pub fn is_lane_action(action: &str) -> bool {
    matches!(action, "send" | "object" | "close" | "reopen")
}

/// The lane side of a lane action ([`is_lane_action`]): the transition, refused for a lane the
/// supervisor owns, then a `lane_events` row. `send` and `reopen` are always refused: a lane
/// without a goal is history that nothing drives ([`HubError::LegacyLaneHistorical`]), and a
/// goal's lane is the supervisor's. The error is the conflict message.
pub async fn apply_lane_action(
    pool: &SqlitePool,
    lane_key: &str,
    action: &str,
    note: &str,
    force: bool,
) -> std::result::Result<(), String> {
    let supervisor_owned = || {
        format!(
            "{}: lane {lane_key} belongs to a supervisor goal; act on it through the supervisor",
            crate::supervisor::SUPERVISOR_OWNED
        )
    };
    let (target, reason) = match action {
        "object" => (crate::lanes::state::LaneStatus::Blocked, note.to_owned()),
        "close" => {
            let reason = if !force || note.starts_with("forced:") {
                note.to_owned()
            } else if note.is_empty() {
                "forced: closed from tracker".into()
            } else {
                format!("forced: {note}")
            };
            (crate::lanes::state::LaneStatus::Closed, reason)
        }
        "send" | "reopen" => {
            return Err(
                match crate::supervisor::supervisor_owns_lane(pool, lane_key).await {
                    Ok(true) => supervisor_owned(),
                    Ok(false) => HubError::LegacyLaneHistorical(format!(
                        "lane {lane_key} has no goal and is history; adopt it to continue"
                    ))
                    .to_string(),
                    Err(error) => error.to_string(),
                },
            );
        }
        other => return Err(format!("unknown lane action {other}")),
    };
    // A lane the supervisor owns changes only through the supervisor; the UPDATE itself
    // refuses it, also when it was adopted a moment ago.
    match crate::lanes::state::transition_unless_supervised(
        pool,
        lane_key,
        target,
        Some(&reason),
    )
    .await
    {
        Ok(true) => {}
        Ok(false) => return Err(supervisor_owned()),
        Err(error) => return Err(error.to_string()),
    }
    let kind = if action == "object" {
        "blocked"
    } else {
        "lane_action"
    };
    let _ = sqlx::query(
        "INSERT INTO lane_events(lane_key, lead_session_key, kind, body, created_at) VALUES(?,?,?,?,?)",
    )
    .bind(lane_key)
    .bind("tracker")
    .bind(kind)
    .bind(note)
    .bind(now_rfc3339())
    .execute(pool)
    .await;
    Ok(())
}
