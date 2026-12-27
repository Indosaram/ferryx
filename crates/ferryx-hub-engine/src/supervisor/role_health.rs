//! Per-role model health of the supervisor engine (supervisor parity T4).
//!
//! Every engine turn is one `supervisor_model_calls` row with its role (`conversation`,
//! `decision`, `convergence`, `owner_ingest`) and outcome, so whether a role's model works is
//! read from that table, never guessed: a role is `failing` once its last [`FAILING_AFTER`]
//! calls since its last successful one all failed, `ok` once it answered, and `idle` with no
//! call at all. An owner cancellation ([`IGNORED_OUTCOMES`]) is not a model failure and neither
//! counts nor resets.
//!
//! This is status, not a breaker: nothing here skips or delays a call (moving off an unavailable
//! model is mhc's own fallback). Following acard todo 10, entering and leaving `failing` is
//! logged (`warn` once on entry, `info` once on recovery) and listed in hub status
//! (`supervisorRoles`, readiness-style code [`ROLE_FAILING`]). The owner is told too, once on
//! entry and once on recovery ([`alert_owner`], run by the owner alert delivery tick, which
//! knows the owner session): the last alert per role is kept in `hub_meta`
//! ([`ALERT_KEY_PREFIX`]), so a restart while a role fails, or after it recovered, does not
//! ring again. A flapping role is one episode: the recovery line waits until the role kept
//! answering for [`RECOVERY_SETTLE`], and a new failing line waits [`REALERT_COOLDOWN`] after it.
//!
//! Owner requests the supervisor took on (`owner_answer_obligations`) are watched the same way
//! as the pseudo-role [`OWNER_TURN`]: it fails while a request is still unanswered past its SLA
//! (the 30-minute holding window), and the owner is told once each way like for a model role.
//! Every line is an `action` report (its recovery a `result`) under the topic
//! `supervisor-role:<role>` ([`TOPIC_PREFIX`]). A role entering failure wakes the owner alert
//! loop at once ([`alert_wake`]), so the line goes out when the third failure is recorded, not
//! only at the loop's next minute: on 2026-12-14 the `decision` role failed a third time at
//! 02:29 UTC and the owner heard it at 11:50.
use std::collections::BTreeMap;
use std::sync::{Mutex, OnceLock, PoisonError};
use std::time::Duration;

use serde::Serialize;
use sqlx::SqlitePool;

use crate::report_gate::Salience;
use crate::supervisor::obligations::{REFUSED, REMINDER_WINDOW_SECS, STOPPED};

/// Roles reported, in this order.
pub const ROLES: [&str; 4] = ["conversation", "decision", "convergence", "owner_ingest"];
/// Consecutive failed calls (since the role's last success) that make a role failing.
pub const FAILING_AFTER: i64 = 3;
/// Outcomes that say nothing about the model: the owner or the hub ended the turn.
pub const IGNORED_OUTCOMES: [&str; 2] = ["cancelled", "MHC_CANCELLED"];
/// Status code of a failing role, in the style of the readiness codes.
pub const ROLE_FAILING: &str = "SUPERVISOR_ROLE_FAILING";
/// `hub_meta` key prefix of the last owner alert about a role: the value is
/// `failing:<failingSince>` once the owner was told the role fails (with `;healthyAt=<ms>` while
/// it answers again inside [`RECOVERY_SETTLE`]), `ok:<ms>` once he was told it recovered (`ok`
/// in a mark written before the time was kept).
pub const ALERT_KEY_PREFIX: &str = "supervisor_role_alert:";
/// Value prefix of an [`ALERT_KEY_PREFIX`] entry of a failure alert.
const ALERTED_FAILING: &str = "failing:";
/// Separator of the time a failing role was first seen answering again.
const HEALTHY_AT: &str = ";healthyAt=";
/// Value prefix of an [`ALERT_KEY_PREFIX`] entry of a recovery alert, followed by its time.
const ALERTED_OK: &str = "ok:";
/// How long a role the owner knows as failing must keep answering before he is told it
/// recovered. A flap back into `failing` inside the window starts it over.
pub const RECOVERY_SETTLE: Duration = Duration::from_secs(5 * 60);
/// How long after a recovery line a new failure of the same role waits before it is told.
pub const REALERT_COOLDOWN: Duration = Duration::from_secs(60 * 60);
/// Pseudo-role of the owner requests nothing answered within their SLA.
pub const OWNER_TURN: &str = "owner_turn";
/// Status code of an owner request past its SLA.
pub const OWNER_REPLY_OVERDUE: &str = "OWNER_REPLY_OVERDUE";
/// Topic key prefix of the owner alerts about a role: one topic per role.
pub const TOPIC_PREFIX: &str = "supervisor-role:";
/// Requests admitted longer ago than this no longer count as overdue: they belong to an
/// episode the owner was already told about, or to a hub that was not running.
const OVERDUE_LOOKBACK_SECS: i64 = 24 * 60 * 60;

/// Woken when a role enters failure, so the owner alert loop
/// ([`crate::owner_alert::serve_delivery`]) tells him now rather than at its next minute.
pub fn alert_wake() -> &'static tokio::sync::Notify {
    static WAKE: OnceLock<tokio::sync::Notify> = OnceLock::new();
    WAKE.get_or_init(tokio::sync::Notify::new)
}

/// One role's model health.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RoleHealth {
    pub role: String,
    /// `ok`, `failing` or `idle`.
    pub state: &'static str,
    /// [`ROLE_FAILING`] while failing.
    pub code: Option<&'static str>,
    /// Failed calls since the role's last success.
    pub consecutive_failures: i64,
    /// Typed outcome of the newest failed call since the last success.
    pub last_error: Option<String>,
    /// When the first of those failed calls was made: failing since then.
    pub failing_since: Option<String>,
    pub last_ok_at: Option<String>,
    pub last_call_at: Option<String>,
}

impl RoleHealth {
    pub fn failing(&self) -> bool {
        self.state == "failing"
    }
}

/// The health of `role` from its recorded calls.
pub async fn role(pool: &SqlitePool, role: &str) -> Result<RoleHealth, sqlx::Error> {
    let ignored = IGNORED_OUTCOMES.join("','");
    let (last_ok_at, last_call_at): (Option<String>, Option<String>) = sqlx::query_as(&format!(
        "SELECT MAX(CASE WHEN outcome = 'ok' THEN created_at END), MAX(created_at)
           FROM supervisor_model_calls WHERE role = ? AND outcome NOT IN ('{ignored}')"
    ))
    .bind(role)
    .fetch_one(pool)
    .await?;
    let (failures, since): (i64, Option<String>) = sqlx::query_as(&format!(
        "SELECT COUNT(*), MIN(created_at) FROM supervisor_model_calls
          WHERE role = ? AND outcome <> 'ok' AND outcome NOT IN ('{ignored}')
            AND (? IS NULL OR julianday(created_at) > julianday(?))"
    ))
    .bind(role)
    .bind(&last_ok_at)
    .bind(&last_ok_at)
    .fetch_one(pool)
    .await?;
    let last_error: Option<String> = if failures > 0 {
        sqlx::query_scalar(&format!(
            "SELECT outcome FROM supervisor_model_calls
              WHERE role = ? AND outcome <> 'ok' AND outcome NOT IN ('{ignored}')
              ORDER BY julianday(created_at) DESC, id DESC LIMIT 1"
        ))
        .bind(role)
        .fetch_optional(pool)
        .await?
    } else {
        None
    };
    let state = if last_call_at.is_none() {
        "idle"
    } else if failures >= FAILING_AFTER {
        "failing"
    } else {
        "ok"
    };
    Ok(RoleHealth {
        role: role.to_owned(),
        state,
        code: (state == "failing").then_some(ROLE_FAILING),
        consecutive_failures: failures,
        last_error,
        failing_since: (failures > 0).then_some(since).flatten(),
        last_ok_at,
        last_call_at,
    })
}

/// Every role of [`ROLES`].
pub async fn roles(pool: &SqlitePool) -> Result<Vec<RoleHealth>, sqlx::Error> {
    let mut out = Vec::with_capacity(ROLES.len());
    for name in ROLES {
        out.push(role(pool, name).await?);
    }
    Ok(out)
}

/// The owner requests the supervisor owes an answer, as the pseudo-role [`OWNER_TURN`] at
/// `now`: `failing` while any request admitted in the last day is still unanswered past its SLA
/// (the holding window), with how many and since when. A request the owner stopped, or whose
/// answer may have reached him (`uncertain`), is not overdue.
pub async fn owner_turns(
    pool: &SqlitePool,
    now: chrono::DateTime<chrono::Utc>,
) -> Result<RoleHealth, sqlx::Error> {
    let due = now - chrono::Duration::seconds(REMINDER_WINDOW_SECS);
    let floor = now - chrono::Duration::seconds(OVERDUE_LOOKBACK_SECS);
    let (overdue, since, newest): (i64, Option<String>, Option<String>) = sqlx::query_as(
        "SELECT COUNT(*), MIN(admitted_at), MAX(admitted_at) FROM owner_answer_obligations
          WHERE answered_at IS NULL AND turn_status NOT IN (?, ?) AND delivery_state <> 'uncertain'
            AND julianday(admitted_at) <= julianday(?) AND julianday(admitted_at) > julianday(?)",
    )
    .bind(STOPPED)
    .bind(REFUSED)
    .bind(due.to_rfc3339())
    .bind(floor.to_rfc3339())
    .fetch_one(pool)
    .await?;
    let failing = overdue > 0;
    Ok(RoleHealth {
        role: OWNER_TURN.to_owned(),
        state: if failing { "failing" } else { "ok" },
        code: failing.then_some(OWNER_REPLY_OVERDUE),
        consecutive_failures: overdue,
        last_error: failing.then(|| OWNER_REPLY_OVERDUE.to_owned()),
        failing_since: since,
        last_ok_at: None,
        last_call_at: newest,
    })
}

/// A change of a role between failing and not failing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Transition {
    EnteredFailure,
    Recovered,
}

/// The failing state one hub generation last observed per role (in its
/// [`super::runtime::SupervisorRuntime`]). It only decides what is logged; the owner alert is
/// deduplicated durably in `hub_meta` ([`alert_owner`]), whatever this holds.
#[derive(Default)]
pub struct RoleObservations(Mutex<BTreeMap<String, bool>>);

impl RoleObservations {
    /// Notes `health` against the state last observed for its role and returns the transition,
    /// if any. The first observation of a role in a generation is a transition only when it is
    /// failing, so a restart while a role fails logs it once and a healthy start logs nothing.
    pub fn note(&self, health: &RoleHealth) -> Option<Transition> {
        let mut seen = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let failing = health.failing();
        let before = seen.insert(health.role.clone(), failing);
        match (before, failing) {
            (Some(false) | None, true) => Some(Transition::EnteredFailure),
            (Some(true), false) => Some(Transition::Recovered),
            _ => None,
        }
    }
}

/// Re-reads `role` after one of its calls was recorded and logs a transition once against
/// `observations`: `warn` on entering failure, `info` on recovery. The owner hears about it
/// from [`alert_owner`], which entering failure wakes ([`alert_wake`]). Returns the transition.
pub async fn observe(
    pool: &SqlitePool,
    observations: &RoleObservations,
    name: &str,
) -> Option<Transition> {
    if !ROLES.contains(&name) {
        return None;
    }
    let health = match role(pool, name).await {
        Ok(health) => health,
        Err(error) => {
            tracing::debug!(%error, role = %name, "supervisor role health was not read");
            return None;
        }
    };
    let transition = observations.note(&health);
    match transition {
        Some(Transition::EnteredFailure) => {
            tracing::warn!(
                role = %health.role,
                code = ROLE_FAILING,
                last_error = ?health.last_error.as_deref().map(crate::outbound_redact::redact),
                failing_since = ?health.failing_since,
                failures = health.consecutive_failures,
                "a supervisor role's model calls are failing"
            );
            alert_wake().notify_one();
        }
        Some(Transition::Recovered) => tracing::info!(
            role = %health.role,
            "a supervisor role's model calls recovered"
        ),
        None => {}
    }
    transition
}

/// Tells the owner, through the owner alert path ([`crate::owner_alert::notify_report`]), once
/// when a role (or [`OWNER_TURN`]) enters `failing` and once when it has answered again for
/// [`RECOVERY_SETTLE`]. A role that keeps flapping (failing, one answer, failing again) is one
/// episode: no new failing
/// line while the owner still knows it as failing, and no recovery line until it stays healthy
/// for the settle window. After a recovery line, a new failing line waits out
/// [`REALERT_COOLDOWN`]. What he was last told, and since when the role is healthy again, is
/// kept per role in `hub_meta` ([`ALERT_KEY_PREFIX`]), so restarts neither repeat nor lose a
/// line. The line is queued before the mark is written, so a crash between them at worst
/// repeats a line the report gate then drops as an identical one. Returns how many lines were
/// queued.
pub async fn alert_owner(pool: &SqlitePool, owner_session: &str) -> crate::error::Result<usize> {
    alert_owner_at(pool, owner_session, chrono::Utc::now()).await
}

/// [`alert_owner`] at `now`.
pub async fn alert_owner_at(
    pool: &SqlitePool,
    owner_session: &str,
    now: chrono::DateTime<chrono::Utc>,
) -> crate::error::Result<usize> {
    let now_ms = now.timestamp_millis();
    let mut told = 0;
    let mut subjects = roles(pool).await?;
    subjects.push(owner_turns(pool, now).await?);
    for health in subjects {
        let key = format!("{ALERT_KEY_PREFIX}{}", health.role);
        let last: Option<String> = sqlx::query_scalar("SELECT value FROM hub_meta WHERE key = ?")
            .bind(&key)
            .fetch_optional(pool)
            .await?;
        let (next, text) = match (Told::parse(last.as_deref()), health.state) {
            (
                Told::Failing {
                    since,
                    healthy_at: Some(_),
                },
                "failing",
            ) => (
                Told::Failing {
                    since,
                    healthy_at: None,
                },
                None,
            ),
            (
                Told::Failing {
                    since,
                    healthy_at: None,
                },
                "ok",
            ) => (
                Told::Failing {
                    since,
                    healthy_at: Some(now_ms),
                },
                None,
            ),
            (
                Told::Failing {
                    since,
                    healthy_at: Some(at),
                },
                "ok",
            ) => {
                // An owner request that went overdue again inside the window is seen failing by
                // the pass that follows: only model calls can flap between two passes.
                if health.role != OWNER_TURN && failed_since(pool, &health.role, at).await? {
                    (
                        Told::Failing {
                            since,
                            healthy_at: Some(now_ms),
                        },
                        None,
                    )
                } else if now_ms.saturating_sub(at) < millis(RECOVERY_SETTLE) {
                    continue;
                } else {
                    let text = recovered_text(&health.role, &since);
                    (
                        Told::Recovered { at: Some(now_ms) },
                        Some((Salience::Result, text)),
                    )
                }
            }
            (Told::Recovered { at: Some(at) }, "failing")
                if now_ms.saturating_sub(at) < millis(REALERT_COOLDOWN) =>
            {
                continue;
            }
            (Told::Nothing | Told::Recovered { .. }, "failing") => {
                let since = health.failing_since.as_deref().unwrap_or("?");
                let text = failing_text(&health, since);
                (
                    Told::Failing {
                        since: since.to_owned(),
                        healthy_at: None,
                    },
                    Some((Salience::Action, text)),
                )
            }
            _ => continue,
        };
        if let Some((salience, text)) = &text {
            let report = crate::report_gate::Report::new(
                uuid::Uuid::new_v4().to_string(),
                "hub",
                format!("{TOPIC_PREFIX}{}", health.role),
                *salience,
                text.as_str(),
            );
            crate::owner_alert::notify_report(pool, owner_session, &report).await?;
        }
        sqlx::query(
            "INSERT INTO hub_meta(key, value) VALUES(?, ?)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        )
        .bind(&key)
        .bind(next.mark())
        .execute(pool)
        .await?;
        if text.is_none() {
            continue;
        }
        if health.failing() {
            tracing::warn!(role = %health.role, code = ?health.code, "the owner was told a supervisor role is failing");
        } else {
            tracing::info!(role = %health.role, "the owner was told a supervisor role recovered");
        }
        told += 1;
    }
    Ok(told)
}

/// The line telling the owner `health`'s role fails since `since`: its typed code and what the
/// hub does about it.
fn failing_text(health: &RoleHealth, since: &str) -> String {
    let (role, failures) = (&health.role, health.consecutive_failures);
    let error = health.last_error.as_deref().unwrap_or("?");
    if role == OWNER_TURN {
        let minutes = REMINDER_WINDOW_SECS / 60;
        return crate::locale::text(
            &format!("오너 요청 {failures}건이 {minutes}분 넘게 답을 받지 못했습니다 (가장 오래된 요청 `{since}`, `{error}`). 수퍼바이저가 해당 대화를 이어서 답하도록 다시 시도합니다. 계속 답이 없으면 수퍼바이저 엔진 상태를 확인해 주세요."),
            &format!("{failures} owner request(s) got no answer for over {minutes} minutes (oldest `{since}`, `{error}`). The supervisor continues those conversations to answer them; if no answer comes, check the supervisor engine."),
        );
    }
    crate::locale::text(
        &format!("수퍼바이저 모델 역할 `{role}`의 호출이 `{since}` 이후 {failures}번 연속 실패했습니다 (마지막 오류 `{error}`). 이 역할이 필요한 작업은 멈춘 채 자동으로 다시 시도됩니다. 역할의 모델이나 계정을 확인해 주세요."),
        &format!("Supervisor model role `{role}` has failed {failures} calls in a row since `{since}` (last error `{error}`). Work that needs it waits and is retried automatically; check the role's model or its account."),
    )
}

/// The line telling the owner `role`, failing since `since`, works again.
fn recovered_text(role: &str, since: &str) -> String {
    if role == OWNER_TURN {
        return crate::locale::text(
            &format!("답이 밀린 오너 요청이 더 이상 없습니다 (`{since}`부터 밀려 있었음)."),
            &format!("No owner request is overdue anymore (they were overdue since `{since}`)."),
        );
    }
    crate::locale::text(
        &format!("수퍼바이저 모델 역할 `{role}`이 다시 응답합니다 (`{since}`부터 실패했었음)."),
        &format!("Supervisor model role `{role}` answers again (it was failing since `{since}`)."),
    )
}

/// What the owner was last told about one role, as kept in `hub_meta`.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Told {
    Nothing,
    /// He was told the role fails since `since`; `healthy_at` is when it was first seen
    /// answering again (epoch ms), while the settle window runs.
    Failing {
        since: String,
        healthy_at: Option<i64>,
    },
    /// He was told the role recovered, at `at` (epoch ms; `None` for a mark written before
    /// the time was kept).
    Recovered {
        at: Option<i64>,
    },
}

impl Told {
    fn parse(value: Option<&str>) -> Self {
        let Some(value) = value else {
            return Self::Nothing;
        };
        if let Some(rest) = value.strip_prefix(ALERTED_FAILING) {
            return match rest.split_once(HEALTHY_AT) {
                Some((since, at)) => Self::Failing {
                    since: since.to_owned(),
                    healthy_at: at.parse().ok(),
                },
                None => Self::Failing {
                    since: rest.to_owned(),
                    healthy_at: None,
                },
            };
        }
        match value.strip_prefix(ALERTED_OK) {
            Some(at) => Self::Recovered {
                at: at.parse().ok(),
            },
            None => Self::Recovered { at: None },
        }
    }

    fn mark(&self) -> String {
        match self {
            Self::Nothing => String::new(),
            Self::Failing {
                since,
                healthy_at: None,
            } => format!("{ALERTED_FAILING}{since}"),
            Self::Failing {
                since,
                healthy_at: Some(at),
            } => {
                format!("{ALERTED_FAILING}{since}{HEALTHY_AT}{at}")
            }
            Self::Recovered { at: None } => "ok".to_owned(),
            Self::Recovered { at: Some(at) } => format!("{ALERTED_OK}{at}"),
        }
    }
}

fn millis(duration: Duration) -> i64 {
    i64::try_from(duration.as_millis()).unwrap_or(i64::MAX)
}

/// Whether `role` failed [`FAILING_AFTER`] calls in a row after `since_ms`: it flapped back into
/// `failing` between two passes, so its settle window starts over.
async fn failed_since(pool: &SqlitePool, role: &str, since_ms: i64) -> Result<bool, sqlx::Error> {
    let Some(since) = chrono::DateTime::from_timestamp_millis(since_ms) else {
        return Ok(false);
    };
    let ignored = IGNORED_OUTCOMES.join("','");
    let outcomes: Vec<String> = sqlx::query_scalar(&format!(
        "SELECT outcome FROM supervisor_model_calls
          WHERE role = ? AND outcome NOT IN ('{ignored}')
            AND julianday(created_at) > julianday(?)
          ORDER BY julianday(created_at), id"
    ))
    .bind(role)
    .bind(since.to_rfc3339())
    .fetch_all(pool)
    .await?;
    let mut run = 0;
    for outcome in outcomes {
        run = if outcome == "ok" { 0 } else { run + 1 };
        if run >= FAILING_AFTER {
            return Ok(true);
        }
    }
    Ok(false)
}
