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

#[cfg(test)]
mod tests {
    use super::*;

    async fn call(pool: &SqlitePool, role: &str, outcome: &str, at: &str) {
        sqlx::query(
            "INSERT INTO supervisor_model_calls(cause, role, prompt_bytes, outcome, ms, created_at)
             VALUES('test', ?, 1, ?, 1, ?)",
        )
        .bind(role)
        .bind(outcome)
        .bind(at)
        .execute(pool)
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn a_role_fails_after_three_failures_since_its_last_success_and_recovers_on_one() {
        let pool = crate::storage::memory().await.unwrap();
        let idle = role(&pool, "decision").await.unwrap();
        assert_eq!((idle.state, idle.code), ("idle", None));

        call(&pool, "decision", "ok", "2026-12-09T08:00:00+00:00").await;
        call(
            &pool,
            "decision",
            "MHC_PROVIDER",
            "2026-12-09T09:00:00+00:00",
        )
        .await;
        call(
            &pool,
            "decision",
            "MHC_CANCELLED",
            "2026-12-09T09:30:00+00:00",
        )
        .await;
        call(
            &pool,
            "decision",
            "MHC_TIMEOUT",
            "2026-12-09T10:00:00+00:00",
        )
        .await;
        let two = role(&pool, "decision").await.unwrap();
        assert_eq!((two.state, two.consecutive_failures), ("ok", 2), "{two:?}");

        call(&pool, "decision", "MHC_QUOTA", "2026-12-09T11:00:00+00:00").await;
        let failing = role(&pool, "decision").await.unwrap();
        assert_eq!(failing.state, "failing");
        assert_eq!(failing.code, Some(ROLE_FAILING));
        assert_eq!(failing.consecutive_failures, 3);
        assert_eq!(failing.last_error.as_deref(), Some("MHC_QUOTA"));
        assert_eq!(
            failing.failing_since.as_deref(),
            Some("2026-12-09T09:00:00+00:00")
        );
        assert_eq!(
            failing.last_ok_at.as_deref(),
            Some("2026-12-09T08:00:00+00:00")
        );
        // Another role is untouched.
        assert_eq!(role(&pool, "conversation").await.unwrap().state, "idle");

        call(&pool, "decision", "ok", "2026-12-09T12:00:00+00:00").await;
        let recovered = role(&pool, "decision").await.unwrap();
        assert_eq!(
            (
                recovered.state,
                recovered.consecutive_failures,
                recovered.failing_since
            ),
            ("ok", 0, None)
        );
        assert_eq!(recovered.last_error, None);
    }

    #[tokio::test]
    async fn a_role_that_never_answered_is_failing_from_its_first_failure() {
        let pool = crate::storage::memory().await.unwrap();
        for at in [
            "2026-12-09T09:00:00+00:00",
            "2026-12-09T09:05:00+00:00",
            "2026-12-09T09:10:00+00:00",
        ] {
            call(&pool, "convergence", "MHC_PROVIDER", at).await;
        }
        let health = role(&pool, "convergence").await.unwrap();
        assert_eq!(health.state, "failing");
        assert_eq!(
            health.failing_since.as_deref(),
            Some("2026-12-09T09:00:00+00:00")
        );
        assert_eq!(health.last_ok_at, None);
        let all = roles(&pool).await.unwrap();
        assert_eq!(
            all.iter()
                .map(|role| role.role.as_str())
                .collect::<Vec<_>>(),
            ROLES
        );
    }

    /// One log on entering failure and one on recovery, never one per call.
    #[test]
    fn transitions_are_reported_once_each_way() {
        let health = |state: &'static str| RoleHealth {
            role: "transition-test-role".into(),
            state,
            code: None,
            consecutive_failures: 0,
            last_error: None,
            failing_since: None,
            last_ok_at: None,
            last_call_at: None,
        };
        let observations = RoleObservations::default();
        let note = |health: &RoleHealth| observations.note(health);
        assert_eq!(
            note(&health("ok")),
            None,
            "a healthy first sighting is silent"
        );
        assert_eq!(note(&health("failing")), Some(Transition::EnteredFailure));
        assert_eq!(note(&health("failing")), None);
        assert_eq!(note(&health("ok")), Some(Transition::Recovered));
        assert_eq!(note(&health("ok")), None);
        let fresh = RoleHealth {
            role: "transition-test-fresh".into(),
            ..health("failing")
        };
        assert_eq!(
            note(&fresh),
            Some(Transition::EnteredFailure),
            "a failing first sighting logs once"
        );
        assert_eq!(note(&fresh), None);
        assert_eq!(
            RoleObservations::default().note(&fresh),
            Some(Transition::EnteredFailure),
            "another generation's observations start empty"
        );
    }

    async fn owner_lines(pool: &SqlitePool) -> Vec<String> {
        sqlx::query_scalar("SELECT text FROM chat_outbox ORDER BY id")
            .fetch_all(pool)
            .await
            .unwrap()
    }

    fn at(text: &str) -> chrono::DateTime<chrono::Utc> {
        chrono::DateTime::parse_from_rfc3339(text)
            .unwrap()
            .with_timezone(&chrono::Utc)
    }

    /// The owner hears a role fail once and, once it kept answering for the settle window,
    /// recover once. Every pass after that, including the first one after a restart (nothing is
    /// kept in memory), rings nothing.
    #[tokio::test]
    async fn the_owner_is_told_once_when_a_role_fails_and_once_when_it_recovers() {
        const OWNER_DM: &str = "owner-dm";
        let pool = crate::storage::memory().await.unwrap();
        call(&pool, "decision", "ok", "2026-12-09T08:00:00+00:00").await;
        call(
            &pool,
            "decision",
            "MHC_PROVIDER",
            "2026-12-09T09:00:00+00:00",
        )
        .await;
        call(
            &pool,
            "decision",
            "MHC_TIMEOUT",
            "2026-12-09T09:10:00+00:00",
        )
        .await;
        let pass = |now: &str| alert_owner_at(&pool, OWNER_DM, at(now));
        assert_eq!(
            pass("2026-12-09T09:15:00+00:00").await.unwrap(),
            0,
            "not failing yet"
        );
        assert!(owner_lines(&pool).await.is_empty());

        call(&pool, "decision", "MHC_QUOTA", "2026-12-09T09:20:00+00:00").await;
        assert_eq!(pass("2026-12-09T09:21:00+00:00").await.unwrap(), 1);
        let lines = owner_lines(&pool).await;
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(lines[0].contains("`decision`"), "{lines:?}");
        assert!(lines[0].contains("`MHC_QUOTA`"), "{lines:?}");

        // A restart, and another failure of the same episode: still the one line.
        assert_eq!(pass("2026-12-09T09:22:00+00:00").await.unwrap(), 0);
        call(
            &pool,
            "decision",
            "MHC_PROVIDER",
            "2026-12-09T09:30:00+00:00",
        )
        .await;
        assert_eq!(pass("2026-12-09T09:31:00+00:00").await.unwrap(), 0);
        assert_eq!(owner_lines(&pool).await.len(), 1);

        call(&pool, "decision", "ok", "2026-12-09T10:00:00+00:00").await;
        assert_eq!(
            pass("2026-12-09T10:01:00+00:00").await.unwrap(),
            0,
            "the settle window runs"
        );
        assert_eq!(
            pass("2026-12-09T10:04:00+00:00").await.unwrap(),
            0,
            "still settling"
        );
        assert_eq!(pass("2026-12-09T10:06:00+00:00").await.unwrap(), 1);
        let lines = owner_lines(&pool).await;
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert!(lines[1].contains("`decision`"), "{lines:?}");
        assert_ne!(lines[1], lines[0]);
        assert_eq!(
            pass("2026-12-09T10:07:00+00:00").await.unwrap(),
            0,
            "a restart after recovery"
        );
        assert_eq!(owner_lines(&pool).await.len(), 2);
        let stored: String = sqlx::query_scalar("SELECT value FROM hub_meta WHERE key = ?")
            .bind(format!("{ALERT_KEY_PREFIX}decision"))
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(
            stored,
            format!("ok:{}", at("2026-12-09T10:06:00+00:00").timestamp_millis())
        );
    }

    /// A role that flaps (three failures, one answer, again and again) is one episode: one
    /// failing line, no recovery while it keeps flapping, whether a pass sees it failing or the
    /// flap falls between two passes, one recovery once it stayed healthy for the settle
    /// window, and no new failing line inside the cooldown after that.
    #[tokio::test]
    async fn a_flapping_role_is_told_once_and_recovers_only_after_it_settles() {
        const OWNER_DM: &str = "owner-dm";
        let pool = crate::storage::memory().await.unwrap();
        let minute = |m: i64| at("2026-12-09T09:00:00+00:00") + chrono::Duration::seconds(m * 60);
        let pass =
            |m: i64| alert_owner_at(&pool, OWNER_DM, minute(m) + chrono::Duration::seconds(30));
        let mut told = 0;
        for cycle in 0..6 {
            let base = cycle * 4;
            for offset in 0..3 {
                call(
                    &pool,
                    "decision",
                    "MHC_PROVIDER",
                    &minute(base + offset).to_rfc3339(),
                )
                .await;
            }
            if cycle % 2 == 0 {
                told += pass(base + 2).await.unwrap();
            }
            call(&pool, "decision", "ok", &minute(base + 3).to_rfc3339()).await;
            told += pass(base + 3).await.unwrap();
        }
        assert_eq!(told, 1, "one failing line for the whole flapping episode");
        assert_eq!(owner_lines(&pool).await.len(), 1);

        assert_eq!(
            pass(26).await.unwrap(),
            0,
            "healthy for less than the settle window"
        );
        assert_eq!(pass(29).await.unwrap(), 1, "healthy for the settle window");
        assert_eq!(owner_lines(&pool).await.len(), 2);

        for m in 30..33 {
            call(&pool, "decision", "MHC_PROVIDER", &minute(m).to_rfc3339()).await;
        }
        assert_eq!(
            pass(33).await.unwrap(),
            0,
            "inside the cooldown after the recovery line"
        );
        assert_eq!(pass(88).await.unwrap(), 0, "still inside the cooldown");
        assert_eq!(
            pass(90).await.unwrap(),
            1,
            "the role still fails after the cooldown"
        );
        assert_eq!(pass(91).await.unwrap(), 0, "a restart repeats nothing");
        assert_eq!(owner_lines(&pool).await.len(), 3);
    }

    /// The gate decisions recorded for a role's topic: (salience, decision), oldest first.
    async fn topic_reports(pool: &SqlitePool, role: &str) -> Vec<(String, String)> {
        sqlx::query_as(
            "SELECT salience, decision FROM report_suppressions WHERE topic_key = ? ORDER BY rowid",
        )
        .bind(format!("{TOPIC_PREFIX}{role}"))
        .fetch_all(pool)
        .await
        .unwrap()
    }

    fn sent(salience: &str) -> (String, String) {
        (salience.to_owned(), "sent".to_owned())
    }

    /// `minutes` after 2026-12-14T01:00 UTC.
    fn t(minutes: i64) -> chrono::DateTime<chrono::Utc> {
        at("2026-12-14T01:00:00+00:00") + chrono::Duration::minutes(minutes)
    }

    async fn call_at(pool: &SqlitePool, role: &str, outcome: &str, when: i64) {
        call(pool, role, outcome, &t(when).to_rfc3339()).await;
    }

    /// One or two faults say nothing; the third raises exactly one `action` alert under the
    /// role's own topic, with the role and its typed code, at the first pass after it (one
    /// minute, well inside five); the recovery is one `result` line.
    #[tokio::test]
    async fn supervisor_role_alert_three_faults_raise_one_action_alert_and_one_recovery() {
        const OWNER_DM: &str = "owner-dm";
        let pool = crate::storage::memory().await.unwrap();
        let pass = |minutes: i64| alert_owner_at(&pool, OWNER_DM, t(minutes));
        call_at(&pool, "decision", "ok", 0).await;
        call_at(&pool, "decision", "MHC_PROVIDER", 28).await;
        assert_eq!(pass(29).await.unwrap(), 0, "one fault");
        call_at(&pool, "decision", "MHC_PROVIDER", 58).await;
        assert_eq!(pass(59).await.unwrap(), 0, "two faults");
        assert!(owner_lines(&pool).await.is_empty());
        assert!(topic_reports(&pool, "decision").await.is_empty());

        call_at(&pool, "decision", "MHC_PROVIDER", 89).await;
        assert_eq!(pass(90).await.unwrap(), 1, "the third fault");
        let lines = owner_lines(&pool).await;
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(
            lines[0].contains("`decision`") && lines[0].contains("`MHC_PROVIDER`"),
            "{lines:?}"
        );
        let reports = topic_reports(&pool, "decision").await;
        assert_eq!(reports, [sent("action")]);
        for minutes in [91, 95] {
            assert_eq!(pass(minutes).await.unwrap(), 0, "one alert per episode");
        }

        call_at(&pool, "decision", "ok", 100).await;
        assert_eq!(pass(101).await.unwrap(), 0, "the settle window runs");
        assert_eq!(pass(107).await.unwrap(), 1, "the recovery");
        let reports = topic_reports(&pool, "decision").await;
        assert_eq!(reports, [sent("action"), sent("result")]);
        assert_eq!(owner_lines(&pool).await.len(), 2);
    }

    /// The third fault in a row is the transition that wakes the owner alert loop; the first two
    /// are not.
    #[tokio::test]
    async fn supervisor_role_alert_the_third_fault_wakes_the_alert_loop() {
        let pool = crate::storage::memory().await.unwrap();
        let observations = RoleObservations::default();
        call_at(&pool, "owner_ingest", "ok", 0).await;
        assert_eq!(observe(&pool, &observations, "owner_ingest").await, None);
        for (fault, when) in [(1, 61), (2, 85)] {
            call_at(&pool, "owner_ingest", "MHC_PROVIDER", when).await;
            let seen = observe(&pool, &observations, "owner_ingest").await;
            assert_eq!(seen, None, "fault {fault}");
        }
        call_at(&pool, "owner_ingest", "MHC_PROVIDER", 100).await;
        assert_eq!(
            observe(&pool, &observations, "owner_ingest").await,
            Some(Transition::EnteredFailure)
        );
        tokio::time::timeout(std::time::Duration::from_secs(5), alert_wake().notified())
            .await
            .expect("entering failure leaves a wake for the alert loop");
    }

    /// An owner request nothing answered within its SLA is one `action` alert under
    /// `supervisor-role:owner_turn`; a stopped one does not count; once it is answered and stays
    /// so for the settle window, one `result` line.
    #[tokio::test]
    async fn supervisor_role_alert_an_owner_request_past_its_sla_is_told_once() {
        use crate::supervisor::obligations::{mark_answered, open_obligation, update_status};
        const OWNER_DM: &str = "owner-dm";
        let pool = crate::storage::memory().await.unwrap();
        let open = |id: &'static str| open_obligation(&pool, "slack", "c", id, None, None);
        open("m-1").await.unwrap();
        open("m-2").await.unwrap();
        sqlx::query("UPDATE owner_answer_obligations SET admitted_at = ?")
            .bind(t(60).to_rfc3339())
            .execute(&pool)
            .await
            .unwrap();
        update_status(&pool, "slack", "m-2", STOPPED).await.unwrap();
        let pass = |minutes: i64| alert_owner_at(&pool, OWNER_DM, t(minutes));

        assert_eq!(pass(80).await.unwrap(), 0, "inside its SLA");
        let health = owner_turns(&pool, t(91)).await.unwrap();
        assert_eq!(health.state, "failing", "{health:?}");
        assert_eq!(health.consecutive_failures, 1, "stopped ones do not count");
        assert_eq!(pass(91).await.unwrap(), 1, "past its SLA");
        let lines = owner_lines(&pool).await;
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(lines[0].contains(OWNER_REPLY_OVERDUE), "{lines:?}");
        assert_eq!(topic_reports(&pool, OWNER_TURN).await, [sent("action")]);
        assert_eq!(pass(93).await.unwrap(), 0, "told once");

        mark_answered(&pool, "slack", "m-1").await.unwrap();
        assert_eq!(pass(100).await.unwrap(), 0, "the settle window runs");
        assert_eq!(pass(106).await.unwrap(), 1, "answered");
        let reports = topic_reports(&pool, OWNER_TURN).await;
        assert_eq!(reports, [sent("action"), sent("result")]);
    }
}
