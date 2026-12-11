//! Per-role model health of the supervisor engine (supervisor parity T4).
//!
//! Every engine turn is one `supervisor_model_calls` row with its role (`conversation`,
//! `decision`, `convergence`, `owner_ingest`) and outcome, so whether a role's model works is
//! read from that table, never guessed: a role is `failing` once its last [`FAILING_AFTER`]
//! calls since its last successful one all failed, `ok` once it answered, and `idle` with no
//! call at all. An owner cancellation ([`IGNORED_OUTCOMES`]) is not a model failure and neither
//! counts nor resets.
//!
//! This is status, not a breaker: nothing here skips or delays a call (the model availability
//! breaker is `model_health`'s). Following acard todo 10, entering and leaving `failing` is
//! logged (`warn` once on entry, `info` once on recovery) and listed in hub status
//! (`supervisorRoles`, readiness-style code [`ROLE_FAILING`]); no owner notice is queued.
use std::collections::BTreeMap;
use std::sync::{Mutex, OnceLock, PoisonError};

use serde::Serialize;
use sqlx::SqlitePool;

/// Roles reported, in this order.
pub const ROLES: [&str; 4] = ["conversation", "decision", "convergence", "owner_ingest"];
/// Consecutive failed calls (since the role's last success) that make a role failing.
pub const FAILING_AFTER: i64 = 3;
/// Outcomes that say nothing about the model: the owner or the hub ended the turn.
pub const IGNORED_OUTCOMES: [&str; 1] = ["MHC_CANCELLED"];
/// Status code of a failing role, in the style of the readiness codes.
pub const ROLE_FAILING: &str = "SUPERVISOR_ROLE_FAILING";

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

/// A change of a role between failing and not failing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Transition {
    EnteredFailure,
    Recovered,
}

/// The failing state last observed per role in this process.
fn observed() -> &'static Mutex<BTreeMap<String, bool>> {
    static OBSERVED: OnceLock<Mutex<BTreeMap<String, bool>>> = OnceLock::new();
    OBSERVED.get_or_init(|| Mutex::new(BTreeMap::new()))
}

/// Notes `health` against the state last observed for its role and returns the transition, if
/// any. The first observation of a role in a process is a transition only when it is failing,
/// so a restart while a role fails logs it once and a healthy start logs nothing.
pub fn note(health: &RoleHealth) -> Option<Transition> {
    let mut seen = observed().lock().unwrap_or_else(PoisonError::into_inner);
    let failing = health.failing();
    let before = seen.insert(health.role.clone(), failing);
    match (before, failing) {
        (Some(false) | None, true) => Some(Transition::EnteredFailure),
        (Some(true), false) => Some(Transition::Recovered),
        _ => None,
    }
}

/// Re-reads `role` after one of its calls was recorded and logs a transition once: `warn` on
/// entering failure, `info` on recovery. Never queues an owner notice (acard todo 10).
pub async fn observe(pool: &SqlitePool, name: &str) {
    if !ROLES.contains(&name) {
        return;
    }
    let health = match role(pool, name).await {
        Ok(health) => health,
        Err(error) => {
            tracing::debug!(%error, role = %name, "supervisor role health was not read");
            return;
        }
    };
    match note(&health) {
        Some(Transition::EnteredFailure) => tracing::warn!(
            role = %health.role,
            code = ROLE_FAILING,
            last_error = ?health.last_error,
            failing_since = ?health.failing_since,
            failures = health.consecutive_failures,
            "a supervisor role's model calls are failing"
        ),
        Some(Transition::Recovered) => tracing::info!(
            role = %health.role,
            "a supervisor role's model calls recovered"
        ),
        None => {}
    }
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
        call(&pool, "decision", "MHC_PROVIDER", "2026-12-09T09:00:00+00:00").await;
        call(&pool, "decision", "MHC_CANCELLED", "2026-12-09T09:30:00+00:00").await;
        call(&pool, "decision", "MHC_TIMEOUT", "2026-12-09T10:00:00+00:00").await;
        let two = role(&pool, "decision").await.unwrap();
        assert_eq!((two.state, two.consecutive_failures), ("ok", 2), "{two:?}");

        call(&pool, "decision", "MHC_QUOTA", "2026-12-09T11:00:00+00:00").await;
        let failing = role(&pool, "decision").await.unwrap();
        assert_eq!(failing.state, "failing");
        assert_eq!(failing.code, Some(ROLE_FAILING));
        assert_eq!(failing.consecutive_failures, 3);
        assert_eq!(failing.last_error.as_deref(), Some("MHC_QUOTA"));
        assert_eq!(failing.failing_since.as_deref(), Some("2026-12-09T09:00:00+00:00"));
        assert_eq!(failing.last_ok_at.as_deref(), Some("2026-12-09T08:00:00+00:00"));
        // Another role is untouched.
        assert_eq!(role(&pool, "conversation").await.unwrap().state, "idle");

        call(&pool, "decision", "ok", "2026-12-09T12:00:00+00:00").await;
        let recovered = role(&pool, "decision").await.unwrap();
        assert_eq!((recovered.state, recovered.consecutive_failures, recovered.failing_since), ("ok", 0, None));
        assert_eq!(recovered.last_error, None);
    }

    #[tokio::test]
    async fn a_role_that_never_answered_is_failing_from_its_first_failure() {
        let pool = crate::storage::memory().await.unwrap();
        for at in ["2026-12-09T09:00:00+00:00", "2026-12-09T09:05:00+00:00", "2026-12-09T09:10:00+00:00"] {
            call(&pool, "convergence", "MHC_PROVIDER", at).await;
        }
        let health = role(&pool, "convergence").await.unwrap();
        assert_eq!(health.state, "failing");
        assert_eq!(health.failing_since.as_deref(), Some("2026-12-09T09:00:00+00:00"));
        assert_eq!(health.last_ok_at, None);
        let all = roles(&pool).await.unwrap();
        assert_eq!(all.iter().map(|role| role.role.as_str()).collect::<Vec<_>>(), ROLES);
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
        assert_eq!(note(&health("ok")), None, "a healthy first sighting is silent");
        assert_eq!(note(&health("failing")), Some(Transition::EnteredFailure));
        assert_eq!(note(&health("failing")), None);
        assert_eq!(note(&health("ok")), Some(Transition::Recovered));
        assert_eq!(note(&health("ok")), None);
        let fresh = RoleHealth { role: "transition-test-fresh".into(), ..health("failing") };
        assert_eq!(note(&fresh), Some(Transition::EnteredFailure), "a failing first sighting logs once");
    }
}
