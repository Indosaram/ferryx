//! Ledger of who drove each lane turn. A person's relayed words and raw typing are recorded
//! as `human_correction`, a confirmed supervisor send as `supervisor_proposal`. Raw keystrokes
//! are never stored as text, and the ledger is never summarized into a profile.
//!
//! `lane_turns` references `lanes(key)`, not `lane_goal`: the ledger is lane provenance and is
//! kept whether or not a goal contract exists, so a contract set later can tell a person's
//! earlier corrections from supervisor sends. Only the goal loop reads it, and the loop never
//! touches a lane without a contract (IS-9), so recording here adds no supervision.
use serde::{Deserialize, Serialize};
use sqlx::SqlitePool;

use super::types::{GoalError, TurnOrigin};
use crate::storage::now_rfc3339;

/// Longest text excerpt a turn row keeps.
pub const TURN_EXCERPT_MAX_CHARS: usize = 240;

/// Request-id prefix of every supervisor goal-loop send: `hub-goal-{lane}-{turn}`.
pub const SUPERVISOR_REQUEST_PREFIX: &str = "hub-goal-";

/// The (goal, revision, ordinal) of a unified-supervisor dispatch request id,
/// `sv-{goal uuid}-r{revision}-d{ordinal}` (see `supervisor::dispatch_request_id`).
pub fn parse_dispatch_request_id(request_id: &str) -> Option<(&str, i64, i64)> {
    let rest = request_id.strip_prefix(crate::supervisor::LANE_KEY_PREFIX)?;
    let (head, ordinal) = rest.rsplit_once("-d")?;
    let (goal_id, revision) = head.rsplit_once("-r")?;
    let revision = revision.parse::<i64>().ok().filter(|value| *value > 0)?;
    let ordinal = ordinal.parse::<i64>().ok().filter(|value| *value > 0)?;
    uuid::Uuid::parse_str(goal_id).ok()?;
    Some((goal_id, revision, ordinal))
}

/// True for a send whose sender records its own turn once the turn is seen starting (the goal
/// loop's `hub-goal-*` and the supervisor dispatcher's `sv-*`), so acceptance alone records
/// nothing.
pub fn records_own_turn(request_id: Option<&str>) -> bool {
    request_id.is_some_and(|id| {
        id.starts_with(SUPERVISOR_REQUEST_PREFIX) || parse_dispatch_request_id(id).is_some()
    })
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Turn {
    pub lane_key: String,
    pub seq: i64,
    pub origin: TurnOrigin,
    pub text_excerpt: Option<String>,
    pub screen_revision: Option<String>,
    pub at: String,
}

/// The hub also relays a person's own words into panes over the owner socket: a Slack
/// approval click, a chat message, a reply in a lane thread.
pub fn relayed_from_a_person(request_id: Option<&str>) -> bool {
    let Some(id) = request_id else { return false };
    id.starts_with("slack-approval:")
        || id.starts_with("chat-")
        || (id.starts_with("lane-") && id.contains("-owner-"))
}

/// Who a send with this request id speaks for, when it drives a lane turn at all.
/// A supervisor dispatch carrying an admitted request's first instruction is
/// `submitted_request`; any later dispatch is `supervisor_proposal`.
pub fn origin_for_request_id(request_id: Option<&str>) -> Option<TurnOrigin> {
    if relayed_from_a_person(request_id) {
        return Some(TurnOrigin::HumanCorrection);
    }
    if let Some((_, revision, ordinal)) = request_id.and_then(parse_dispatch_request_id) {
        return Some(if (revision, ordinal) == (1, 1) {
            TurnOrigin::SubmittedRequest
        } else {
            TurnOrigin::SupervisorProposal
        });
    }
    request_id
        .filter(|id| id.starts_with(SUPERVISOR_REQUEST_PREFIX))
        .map(|_| TurnOrigin::SupervisorProposal)
}

/// One line, secrets redacted, at most [`TURN_EXCERPT_MAX_CHARS`] characters.
pub fn excerpt(text: &str) -> Option<String> {
    let scrubbed = crate::outbound_redact::redact_token(&crate::judge::scrub_for_external(text));
    let line = scrubbed.split_whitespace().collect::<Vec<_>>().join(" ");
    if line.is_empty() {
        return None;
    }
    if line.chars().count() <= TURN_EXCERPT_MAX_CHARS {
        return Some(line);
    }
    let mut short: String = line.chars().take(TURN_EXCERPT_MAX_CHARS - 1).collect();
    short.push('…');
    Some(short)
}

/// The live lane whose pane is `session_id`, if any.
pub async fn lane_of_session(
    pool: &SqlitePool,
    session_id: &str,
) -> Result<Option<String>, GoalError> {
    Ok(sqlx::query_scalar(
        "SELECT key FROM lanes WHERE omo_thread_id = ?
           AND status NOT IN ('closed', 'failed', 'verified_done')
         ORDER BY updated_at DESC LIMIT 1",
    )
    .bind(session_id)
    .fetch_optional(pool)
    .await?)
}

/// Appends one turn. `text` is redacted and capped before it is stored; `None` stores no
/// text at all (raw keystrokes).
pub async fn record_turn(
    pool: &SqlitePool,
    lane_key: &str,
    origin: TurnOrigin,
    text: Option<&str>,
    screen_revision: Option<&str>,
) -> Result<Turn, GoalError> {
    record_turn_at(
        pool,
        lane_key,
        origin,
        text,
        screen_revision,
        &now_rfc3339(),
    )
    .await
}

pub async fn record_turn_at(
    pool: &SqlitePool,
    lane_key: &str,
    origin: TurnOrigin,
    text: Option<&str>,
    screen_revision: Option<&str>,
    at: &str,
) -> Result<Turn, GoalError> {
    let text_excerpt = text.and_then(excerpt);
    let seq: i64 = sqlx::query_scalar(
        "INSERT INTO lane_turns(lane_key, seq, origin, text_excerpt, screen_revision, at)
         SELECT ?, COALESCE(MAX(seq), 0) + 1, ?, ?, ?, ? FROM lane_turns WHERE lane_key = ?
         RETURNING seq",
    )
    .bind(lane_key)
    .bind(origin.as_str())
    .bind(text_excerpt.as_deref())
    .bind(screen_revision)
    .bind(at)
    .bind(lane_key)
    .fetch_one(pool)
    .await?;
    Ok(Turn {
        lane_key: lane_key.to_owned(),
        seq,
        origin,
        text_excerpt,
        screen_revision: screen_revision.map(str::to_owned),
        at: at.to_owned(),
    })
}

/// Records the turn an accepted send drove on a lane pane: a person's relayed words as
/// `human_correction`, a `hub-goal-*` supervisor send as `supervisor_proposal`. Any other
/// request id (auto-answers, lane drive, programs) records nothing. Returns the recorded
/// turn, or `None` when nothing drove a lane turn.
pub async fn record_send_turn(
    pool: &SqlitePool,
    session_id: &str,
    request_id: Option<&str>,
    text: &str,
) -> Result<Option<Turn>, GoalError> {
    let Some(origin) = origin_for_request_id(request_id) else {
        return Ok(None);
    };
    let Some(lane_key) = lane_of_session(pool, session_id).await? else {
        return Ok(None);
    };
    record_turn(pool, &lane_key, origin, Some(text), None)
        .await
        .map(Some)
}

/// Records one raw-typing turn on the lane whose pane is `session_id`, with no text.
/// The caller coalesces a typing burst into one call.
pub async fn record_keystroke_turn(
    pool: &SqlitePool,
    session_id: &str,
) -> Result<Option<Turn>, GoalError> {
    let Some(lane_key) = lane_of_session(pool, session_id).await? else {
        return Ok(None);
    };
    record_turn(pool, &lane_key, TurnOrigin::HumanCorrection, None, None)
        .await
        .map(Some)
}

/// Every turn of a lane, oldest first.
pub async fn turns_of(pool: &SqlitePool, lane_key: &str) -> Result<Vec<Turn>, GoalError> {
    type TurnRow = (i64, String, Option<String>, Option<String>, String);
    let rows: Vec<TurnRow> = sqlx::query_as(
        "SELECT seq, origin, text_excerpt, screen_revision, at FROM lane_turns
         WHERE lane_key = ? ORDER BY seq",
    )
    .bind(lane_key)
    .fetch_all(pool)
    .await?;
    rows.into_iter()
        .map(
            |(seq, origin, text_excerpt, screen_revision, at)| -> Result<Turn, GoalError> {
                Ok(Turn {
                    lane_key: lane_key.to_owned(),
                    seq,
                    origin: origin.parse::<TurnOrigin>()?,
                    text_excerpt,
                    screen_revision,
                    at,
                })
            },
        )
        .collect()
}

fn parse_at(text: &str) -> Option<chrono::DateTime<chrono::Utc>> {
    chrono::DateTime::parse_from_rfc3339(text)
        .ok()
        .map(|value| value.with_timezone(&chrono::Utc))
}

/// The newest human_correction turn recorded strictly after `at` (RFC 3339), if any.
pub async fn latest_human_after(
    pool: &SqlitePool,
    lane_key: &str,
    at: &str,
) -> Result<Option<Turn>, GoalError> {
    let Some(after) = parse_at(at) else {
        return Err(GoalError::InvalidContract(format!(
            "not an RFC 3339 time: {at}"
        )));
    };
    let row: Option<(i64, Option<String>, Option<String>, String)> = sqlx::query_as(
        "SELECT seq, text_excerpt, screen_revision, at FROM lane_turns
         WHERE lane_key = ? AND origin = 'human_correction' ORDER BY seq DESC LIMIT 1",
    )
    .bind(lane_key)
    .fetch_optional(pool)
    .await?;
    // Turns are appended in time order, so the newest human turn is the only candidate.
    Ok(row
        .filter(|(_, _, _, turn_at)| parse_at(turn_at).is_some_and(|value| value > after))
        .map(|(seq, text_excerpt, screen_revision, at)| Turn {
            lane_key: lane_key.to_owned(),
            seq,
            origin: TurnOrigin::HumanCorrection,
            text_excerpt,
            screen_revision,
            at,
        }))
}
