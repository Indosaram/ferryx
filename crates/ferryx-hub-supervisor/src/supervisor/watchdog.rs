//! One hub-generation watchdog that acts on overdue blocks, phase deadlines, spaced retries,
//! and hourly work-rule checks without polling faster than the next due time.

use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use chrono::DateTime;
use ferryx_hub_work::store::{self, Context, Overdue, RuleBreak, StoreError};
use ferryx_hub_work::{decide, BlockKind, Command, Phase, Refusal};
use sqlx::SqlitePool;
use tokio::sync::broadcast::error::RecvError;
use tokio::time::Instant;

use crate::lanes::settle;
use crate::lanes::settle_stop::SessionStopper;

use super::{announce_work, work_apply, SupervisorError, SupervisorRuntime};

const ERROR_RETRY_DELAY: Duration = Duration::from_secs(60);
const RULE_CHECK_INTERVAL: Duration = Duration::from_secs(3600);

static RULE_BREAKS: OnceLock<Mutex<Vec<(String, String)>>> = OnceLock::new();

fn rule_breaks_slot() -> &'static Mutex<Vec<(String, String)>> {
    RULE_BREAKS.get_or_init(|| Mutex::new(Vec::new()))
}

/// The most recent work-rule violations observed by the watchdog, as `(goal_id, rule)` pairs.
pub fn rule_breaks() -> Vec<(String, String)> {
    rule_breaks_slot()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone()
}

/// Runs the watchdog for one hub generation. Subscribes to goal changes before its first pass
/// and sleeps until the earliest due time, a change, the next hourly rule check, or 60 s after
/// a pass that failed.
pub async fn run(
    pool: SqlitePool,
    rt: Arc<SupervisorRuntime>,
    stopper: Option<Arc<dyn SessionStopper>>,
) {
    let mut changes = rt.changes().subscribe();
    let mut next_rule_check = Instant::now();
    // A close interrupted after its intent was recorded is finished first, once.
    match settle::resume_recorded_close_intents(&pool, stopper.as_deref()).await {
        Ok(0) => {}
        Ok(resumed) => tracing::info!(resumed, "recorded lane closes were resumed"),
        Err(error) => tracing::warn!(%error, "recorded lane closes were not resumed"),
    }

    loop {
        if Instant::now() >= next_rule_check {
            check_rules(&pool).await;
            next_rule_check = Instant::now() + RULE_CHECK_INTERVAL;
        }

        let now_ms = chrono::Utc::now().timestamp_millis();
        let next_wake = match pass(&pool, &rt, stopper.as_deref(), now_ms).await {
            Ok(Some(due_ms)) => {
                let wait_ms = u64::try_from(due_ms.saturating_sub(now_ms)).unwrap_or(0);
                (Instant::now() + Duration::from_millis(wait_ms)).min(next_rule_check)
            }
            Ok(None) => next_rule_check,
            Err(error) => {
                tracing::warn!(%error, "watchdog pass failed");
                (Instant::now() + ERROR_RETRY_DELAY).min(next_rule_check)
            }
        };

        tokio::select! {
            received = changes.recv() => {
                match received {
                    Ok(_) | Err(RecvError::Lagged(_)) => {}
                    Err(RecvError::Closed) => {
                        tokio::time::sleep(ERROR_RETRY_DELAY).await;
                    }
                }
            }
            () = tokio::time::sleep_until(next_wake) => {}
        }
    }
}

/// Acts on every overdue block, phase deadline, and ready retry at `now_ms`, then returns the
/// earliest time after `now_ms` at which the next item falls due.
///
/// # Errors
/// Storage errors while reading due items or checking stop state.
pub async fn pass(
    pool: &SqlitePool,
    rt: &SupervisorRuntime,
    stopper: Option<&dyn SessionStopper>,
    now_ms: i64,
) -> Result<Option<i64>, SupervisorError> {
    if !can_act(pool).await? {
        return Ok(None);
    }

    let mut conn = pool.acquire().await?;
    let due = store::overdue(&mut conn, now_ms)
        .await
        .map_err(work_apply::store_error)?;
    drop(conn);

    let mut handled = true;
    for item in due {
        handled &= handle_overdue(pool, rt, item, now_ms).await;
    }

    // A due window is closed by the settlement, which checks the work once more first.
    let now = DateTime::from_timestamp_millis(now_ms).unwrap_or_default();
    let settler = settle::Settler {
        pool,
        runtime: rt,
        stopper,
    };
    let settled = settle::settle_due(settler, now)
        .await
        .map_err(|error| SupervisorError::Storage(error.to_string()))?;

    let mut conn = pool.acquire().await?;
    let runnable = store::runnable(&mut conn, now_ms)
        .await
        .map_err(work_apply::store_error)?;
    if !runnable.is_empty() {
        rt.poke_dispatcher();
    }
    let next = store::next_due(&mut conn, now_ms)
        .await
        .map_err(work_apply::store_error)?;
    if settled && handled {
        return Ok(next);
    }
    let again = now_ms + ERROR_RETRY_DELAY.as_millis() as i64;
    Ok(Some(next.map_or(again, |at| at.min(again))))
}

async fn can_act(pool: &SqlitePool) -> Result<bool, SupervisorError> {
    if !crate::holder::is_holder_now() {
        return Ok(false);
    }
    let stopped: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM supervisor_stop)")
        .fetch_one(pool)
        .await?;
    Ok(!stopped)
}

/// False when `item` failed and is to be tried again.
async fn handle_overdue(
    pool: &SqlitePool,
    rt: &SupervisorRuntime,
    item: Overdue,
    now_ms: i64,
) -> bool {
    match item {
        Overdue::Block { goal_id, block_id } => {
            handle_overdue_block(pool, rt, &goal_id, block_id, now_ms).await
        }
        Overdue::Phase { goal_id } => handle_overdue_phase(pool, rt, &goal_id, now_ms).await,
    }
}

async fn handle_overdue_block(
    pool: &SqlitePool,
    rt: &SupervisorRuntime,
    goal_id: &str,
    block_id: u64,
    now_ms: i64,
) -> bool {
    let work = match work_apply::load(pool, goal_id).await {
        Ok(work) => work,
        Err(error) => {
            tracing::warn!(%goal_id, block_id, %error, "watchdog could not load goal");
            return false;
        }
    };
    let Some(block) = work.blocks.iter().find(|b| b.id == block_id) else {
        return true;
    };

    match block.kind {
        // `settle_due` closes the window.
        BlockKind::ObjectionWindow => true,
        BlockKind::SetupMissing => {
            let can_retry = decide(&work, &Command::ClockRetry, now_ms)
                .is_ok_and(|change| !change.effects.is_empty());
            if can_retry {
                match clock_retry(pool, rt, goal_id, now_ms).await {
                    Ok(()) => true,
                    Err(error) => raced(goal_id, &error),
                }
            } else {
                apply_at(pool, rt, goal_id, Command::Overdue { block_id }, now_ms).await
            }
        }
        _ => apply_at(pool, rt, goal_id, Command::Overdue { block_id }, now_ms).await,
    }
}

async fn handle_overdue_phase(
    pool: &SqlitePool,
    rt: &SupervisorRuntime,
    goal_id: &str,
    now_ms: i64,
) -> bool {
    let work = match work_apply::load(pool, goal_id).await {
        Ok(work) => work,
        Err(error) => {
            tracing::warn!(%goal_id, %error, "watchdog could not load goal for phase deadline");
            return false;
        }
    };
    match work.phase {
        Phase::Checking if work.blocks.is_empty() => {
            let command = Command::OpenBlock {
                kind: BlockKind::CheckerUnavailable,
                reference: None,
                detail: None,
            };
            apply_at(pool, rt, goal_id, command, now_ms).await
        }
        Phase::Sending => {
            rt.poke_dispatcher();
            true
        }
        Phase::Checking | Phase::Queued | Phase::Running | Phase::Done | Phase::Cancelled => true,
    }
}

/// Retries the setup hold of `goal_id` by the clock and tells its conversation.
pub(super) async fn clock_retry(
    pool: &SqlitePool,
    rt: &SupervisorRuntime,
    goal_id: &str,
    now_ms: i64,
) -> Result<(), StoreError> {
    let context = Context {
        revocations: rt.revocations(),
        now_ms,
        delivery: None,
    };
    let applied = store::apply(pool, &context, goal_id, Command::ClockRetry).await?;
    announce_work(rt, &applied);
    let attempt = applied
        .goals
        .iter()
        .find(|work| work.goal_id == goal_id)
        .map_or(0, |work| work.setup_retries);
    if let Err(error) = super::goal_report::report_retry(pool, goal_id, attempt).await {
        tracing::warn!(%goal_id, %error, "the automatic retry was not reported");
    }
    rt.poke_dispatcher();
    Ok(())
}

async fn apply_at(
    pool: &SqlitePool,
    rt: &SupervisorRuntime,
    goal_id: &str,
    command: Command,
    now_ms: i64,
) -> bool {
    let context = Context {
        revocations: rt.revocations(),
        now_ms,
        delivery: None,
    };
    match store::apply(pool, &context, goal_id, command).await {
        Ok(applied) => {
            announce_work(rt, &applied);
            true
        }
        Err(error) => raced(goal_id, &error),
    }
}

/// True when a command was refused only because the goal had moved on.
fn raced(goal_id: &str, error: &StoreError) -> bool {
    let raced = matches!(
        error,
        StoreError::Refused(
            Refusal::Stale
                | Refusal::InvalidCommand(_)
                | Refusal::InvalidPhase(_)
                | Refusal::Blocked
        )
    );
    if raced {
        tracing::debug!(%goal_id, "watchdog command raced with goal state");
    } else {
        tracing::warn!(%goal_id, %error, "watchdog command failed");
    }
    raced
}

async fn check_rules(pool: &SqlitePool) {
    match can_act(pool).await {
        Ok(true) => {}
        Ok(false) => return,
        Err(error) => {
            tracing::warn!(%error, "watchdog could not check holder state for rule check");
            return;
        }
    }

    let mut conn = match pool.acquire().await {
        Ok(conn) => conn,
        Err(error) => {
            tracing::warn!(%error, "watchdog could not acquire connection for rule check");
            return;
        }
    };
    let breaks: Vec<RuleBreak> = match store::broken_rules(&mut conn).await {
        Ok(breaks) => breaks,
        Err(error) => {
            tracing::warn!(%error, "watchdog work-rule check failed");
            return;
        }
    };
    drop(conn);

    let recorded: Vec<(String, String)> = breaks
        .iter()
        .map(|item| (item.goal_id.clone(), item.rule.to_owned()))
        .collect();
    *rule_breaks_slot()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = recorded;

    for RuleBreak { goal_id, rule } in breaks {
        tracing::warn!(%goal_id, rule, "work rule broken");
        let key = format!("work_rule_broken:{goal_id}:{rule}");
        let ko =
            format!("작업 상태 규칙 위반이 감지되었습니다 ({rule}). 허브 상태를 확인해 주세요.");
        let en =
            format!("A work state rule violation was detected ({rule}). Please check hub status.");
        let body = crate::locale::text(&ko, &en);
        if let Err(error) = super::goal_report::report_line(pool, &goal_id, &key, &body).await {
            tracing::warn!(%goal_id, rule, %error, "work rule violation was not reported");
        }
    }
}
