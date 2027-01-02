//! One hub-generation watchdog that acts on overdue blocks, phase deadlines, spaced retries,
//! and hourly work-rule checks without polling faster than the next due time.

use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use chrono::DateTime;
use ferryx_hub_work::store::{self, Context, Overdue, RuleBreak, StoreError};
use ferryx_hub_work::{decide, BlockKind, Command, Phase, Refusal};
use sqlx::SqlitePool;
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::watch;
use tokio::time::Instant;

use crate::lanes::settle;
use crate::lanes::settle_stop::SessionStopper;

use super::owner_commands::stop_changes;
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

/// Runs the watchdog for one hub generation. Subscribes to goal and stop changes before its first
/// pass and sleeps until the earliest due time, a change, the next hourly rule check, or 60 s
/// after a pass that failed or found this process not the holder.
pub async fn run(
    pool: SqlitePool,
    rt: Arc<SupervisorRuntime>,
    stopper: Option<Arc<dyn SessionStopper>>,
) {
    let clock = || chrono::Utc::now().timestamp_millis();
    let sleeping = watch::Sender::new(Instant::now());
    watch_over(pool, rt, stopper, clock, sleeping).await;
}

/// [`run`] on the wall clock `clock`; `sleeping` hears the time each sleep ends at.
async fn watch_over(
    pool: SqlitePool,
    rt: Arc<SupervisorRuntime>,
    stopper: Option<Arc<dyn SessionStopper>>,
    clock: impl Fn() -> i64,
    sleeping: watch::Sender<Instant>,
) {
    let mut changes = rt.changes().subscribe();
    let mut stops = stop_changes();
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

        let now_ms = clock();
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

        // A change that is already waiting ends the sleep at once, so this is none.
        if changes.is_empty() {
            sleeping.send_replace(next_wake);
        }
        tokio::select! {
            _ = stops.changed() => {}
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
    // Taking the lease announces nothing here, so a standby looks again soon. A lifted stop
    // announces itself.
    if !crate::holder::is_holder_now() {
        return Ok(Some(now_ms + ERROR_RETRY_DELAY.as_millis() as i64));
    }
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::supervisor::owner_commands;
    use ferryx_hub_work::testkit::{admit, put};
    use ferryx_hub_work::{limits, Dependency};

    const HOUR_MS: i64 = 3_600_000;

    /// A goal that waits for an event nobody sends; returns it with its limit.
    async fn waiting_goal(pool: &SqlitePool) -> (String, i64) {
        let work = admit(pool, "waiting").await.unwrap();
        let event = ferryx_hub_work::BlockRef::Dependency(Dependency::Event("event-1".to_owned()));
        let blocks = [(BlockKind::ExternalEvent, Some(event))];
        let work = put(pool, &work.goal_id, Phase::Queued, &blocks)
            .await
            .unwrap();
        (work.goal_id, work.blocks[0].escalate_at_ms.unwrap())
    }

    async fn notices(pool: &SqlitePool, goal_id: &str) -> i64 {
        sqlx::query_scalar("SELECT count(*) FROM work_outbox WHERE goal_id = ?")
            .bind(goal_id)
            .fetch_one(pool)
            .await
            .unwrap()
    }

    /// Keeps the paused clock from moving by itself while the database works; dropping the
    /// sender lets it go again.
    fn hold_clock() -> std::sync::mpsc::Sender<()> {
        let (release, held) = std::sync::mpsc::channel::<()>();
        tokio::task::spawn_blocking(move || held.recv());
        release
    }

    /// Starts the watchdog on a wall clock that follows tokio's, `ahead_ms` ahead of it.
    fn start(
        pool: &SqlitePool,
        rt: &Arc<SupervisorRuntime>,
        ahead_ms: i64,
    ) -> (tokio::task::JoinHandle<()>, watch::Receiver<Instant>) {
        let (wall, began) = (chrono::Utc::now().timestamp_millis(), Instant::now());
        let clock = move || wall + ahead_ms + began.elapsed().as_millis() as i64;
        let sleeping = watch::Sender::new(began);
        let slept = sleeping.subscribe();
        let task = tokio::spawn(watch_over(pool.clone(), rt.clone(), None, clock, sleeping));
        (task, slept)
    }

    #[tokio::test]
    async fn a_running_watchdog_tells_a_passed_limit_once_and_reminds_once() {
        let pool = crate::storage::memory().await.unwrap();
        let rt = SupervisorRuntime::of_test_thread();
        let (goal_id, limit) = waiting_goal(&pool).await;
        tokio::time::pause();
        let _clock = hold_clock();
        let wall = chrono::Utc::now().timestamp_millis();
        let began = Instant::now();
        let (task, mut slept) = start(&pool, &rt, 0);

        let mut told = 0;
        // Bounded: the hourly rule check alone gets past both times in fewer rounds.
        for _ in 0..200 {
            slept.changed().await.unwrap();
            let now = notices(&pool, &goal_id).await;
            let passed = began.elapsed().as_millis() as i64;
            if now == 1 && told == 0 {
                assert!(wall + passed + 1_000 >= limit, "told before the limit");
            }
            if now == 2 {
                assert!(passed >= limits::REMINDER_DELAY_MS, "reminded too early");
            }
            told = now;
            if told == 2 {
                break;
            }
            let wake = *slept.borrow_and_update();
            let wait = wake.saturating_duration_since(Instant::now());
            tokio::time::advance(wait + Duration::from_millis(1)).await;
        }
        task.abort();
        assert_eq!(told, 2, "one late notice and one reminder");
    }

    #[tokio::test]
    async fn lifting_a_stop_wakes_the_watchdog() {
        let pool = crate::storage::memory().await.unwrap();
        let rt = SupervisorRuntime::of_test_thread();
        let (goal_id, limit) = waiting_goal(&pool).await;
        owner_commands::stop_all(&pool).await.unwrap();
        let overdue = limit - chrono::Utc::now().timestamp_millis() + HOUR_MS;
        tokio::time::pause();
        let _clock = hold_clock();
        let (task, mut slept) = start(&pool, &rt, overdue);
        slept.changed().await.unwrap();
        assert_eq!(notices(&pool, &goal_id).await, 0);

        // The clock stands still, so only the announcement can end the sleep.
        owner_commands::resume(&pool).await.unwrap();
        while notices(&pool, &goal_id).await == 0 {
            slept.changed().await.unwrap();
        }
        task.abort();
    }

    #[tokio::test]
    async fn a_standby_looks_again_within_a_minute() {
        let pool = crate::storage::memory().await.unwrap();
        let rt = SupervisorRuntime::of_test_thread();
        let standby: crate::holder::HolderGate = Arc::new(|| false);

        let next = crate::holder::scope(standby, pass(&pool, &rt, None, 1_000)).await;

        assert_eq!(next.unwrap(), Some(61_000));
    }
}
