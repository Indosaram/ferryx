//! The due-claim driver: settles a done claim when its objection window closes, for every lane,
//! with or without a supervisor goal. It reads the one earliest due deadline from the lane table
//! (`ix_lanes_objection_due`), sleeps until it, and is woken early by a new claim (its
//! generation's [`SupervisorRuntime::due_signal`]); it never polls.
//! Also the startup resume of closes a crash interrupted.
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use sqlx::SqlitePool;
use tokio::sync::Notify;

use super::settle::{SettleTarget, Settler, HELD_GOAL_CLAIM, SETTLED_REASON};
use super::settle_close::{close_intent, finish_close, CloseRequest};
use super::settle_stop::SessionStopper;
use crate::error::Result;
use crate::supervisor::SupervisorRuntime;

/// How long the driver waits after a failed pass before reading the table again.
const RETRY_AFTER: Duration = Duration::from_secs(30);

/// The claim whose window closes first, of those nothing else holds: lane key, working
/// directory, deadline. An unreadable
/// deadline is due now, so the settlement re-opens a full window for it.
async fn next_due(
    pool: &SqlitePool,
    now: DateTime<Utc>,
) -> Result<Option<(String, String, DateTime<Utc>)>> {
    let sql = format!(
        "SELECT key, cwd, claim_objection_until FROM lanes
          WHERE status = 'done_claimed' AND claim_objection_until IS NOT NULL
            AND close_intent_json IS NULL AND NOT {HELD_GOAL_CLAIM}
          ORDER BY claim_objection_until ASC LIMIT 1"
    );
    let row: Option<(String, String, String)> = sqlx::query_as(&sql).fetch_optional(pool).await?;
    Ok(row.map(|(key, cwd, until)| {
        let due = DateTime::parse_from_rfc3339(&until).map_or(now, |at| at.with_timezone(&Utc));
        (key, cwd, due)
    }))
}

pub struct DueDriver {
    pub pool: SqlitePool,
    /// The hub generation it settles in; its due signal is woken by every recorded claim, so a
    /// deadline earlier than the one slept on is picked up.
    pub runtime: Arc<SupervisorRuntime>,
    pub stopper: Option<Arc<dyn SessionStopper>>,
    /// The wall clock; a test substitutes one that follows tokio's paused time.
    pub clock: Arc<dyn Fn() -> DateTime<Utc> + Send + Sync>,
    /// Notified each time the driver parks on a deadline.
    pub armed: Arc<Notify>,
    /// Notified each time the driver parks with nothing due.
    pub idle: Arc<Notify>,
    /// Notified after each settlement pass.
    pub settled: Arc<Notify>,
}

impl DueDriver {
    pub fn new(
        pool: SqlitePool,
        runtime: Arc<SupervisorRuntime>,
        stopper: Option<Arc<dyn SessionStopper>>,
    ) -> Self {
        Self {
            pool,
            runtime,
            stopper,
            clock: Arc::new(Utc::now),
            armed: Arc::new(Notify::new()),
            idle: Arc::new(Notify::new()),
            settled: Arc::new(Notify::new()),
        }
    }

    async fn retry_later(wake: &Notify) {
        tokio::select! {
            () = tokio::time::sleep(RETRY_AFTER) => {}
            () = wake.notified() => {}
        }
    }

    /// Runs until dropped: settle what is due, sleep until the next deadline or a new claim
    /// (`wake`, its generation's [`SupervisorRuntime::due_signal`]).
    pub async fn run(self, wake: Arc<Notify>) {
        // Closes a crash interrupted after their intent committed are finished first, once.
        match resume_recorded_close_intents(&self.pool, self.stopper.as_deref()).await {
            Ok(0) => {}
            Ok(resumed) => tracing::info!(resumed, "recorded lane closes were resumed"),
            Err(error) => tracing::warn!(%error, "recorded lane closes were not resumed"),
        }
        let mut last: Option<(String, DateTime<Utc>)> = None;
        loop {
            let now = (self.clock)();
            let next = match next_due(&self.pool, now).await {
                Ok(next) => next,
                Err(error) => {
                    tracing::warn!(%error, "the next claim deadline was not read");
                    Self::retry_later(&wake).await;
                    continue;
                }
            };
            let Some((key, cwd, due)) = next else {
                // Bounded: a claim recorded through another generation's runtime pokes no wake
                // here, so the store is read again after the dispatcher's rescan interval.
                self.idle.notify_one();
                tokio::select! {
                    () = tokio::time::sleep(crate::supervisor::DISPATCH_RESCAN) => {}
                    () = wake.notified() => {}
                }
                continue;
            };
            if due > now {
                let wait = (due - now).to_std().unwrap_or_default();
                self.armed.notify_one();
                tokio::select! {
                    () = tokio::time::sleep_until(tokio::time::Instant::now() + wait) => {}
                    () = wake.notified() => {}
                }
                continue;
            }
            // A claim still due after its own pass is not progressing: do not spin on it.
            if last.as_ref() == Some(&(key.clone(), due)) {
                Self::retry_later(&wake).await;
            }
            last = Some((key.clone(), due));
            let settler = Settler {
                pool: &self.pool,
                runtime: &self.runtime,
                stopper: self.stopper.as_deref(),
            };
            match settler
                .settle_claim(
                    SettleTarget {
                        key: &key,
                        cwd: &cwd,
                    },
                    (self.clock)(),
                )
                .await
            {
                Ok(settlement) => tracing::info!(
                    lane = %key,
                    passed = settlement.passed(),
                    detail = %settlement.detail(),
                    "a claim's objection window closed"
                ),
                Err(error) => tracing::warn!(lane = %key, %error, "a claim was not settled"),
            }
            self.settled.notify_one();
        }
    }
}

/// Finishes every live lane that holds a current close intent, without re-running any check: a
/// crash between a goal's committed completion and the lane's own transition resumes here, and
/// so does one after a settled goal claim moved its lane `verified_done` in the completing
/// transaction but before its session was stopped and its worktree removed (the lane still
/// holds a registered worktree). A tree kept for unsent work stays registered, so its close is
/// retried at each start until the work is sent and the tree can go.
/// Returns how many closes were finished; one that fails is logged and left for the next start.
pub async fn resume_recorded_close_intents(
    pool: &SqlitePool,
    stopper: Option<&dyn SessionStopper>,
) -> Result<u64> {
    let keys: Vec<String> = sqlx::query_scalar(
        "SELECT key FROM lanes WHERE close_intent_json IS NOT NULL
            AND (status IN ('working','blocked','not_done','done_claimed')
                 OR (status = 'verified_done' AND EXISTS (
                     SELECT 1 FROM lane_owned_worktrees w
                      WHERE w.lane_key = lanes.key AND w.state = 'registered'
                        AND w.host_id IS NULL)))",
    )
    .fetch_all(pool)
    .await?;
    let mut resumed = 0;
    for key in keys {
        if close_intent(pool, &key).await?.is_none() {
            continue;
        }
        let request = CloseRequest {
            key: &key,
            reason: SETTLED_REASON,
            resumed: true,
            stopper,
        };
        match finish_close(pool, request).await {
            Ok(()) => resumed += 1,
            Err(error) => tracing::warn!(lane = %key, %error, "a recorded close was not resumed"),
        }
    }
    Ok(resumed)
}
