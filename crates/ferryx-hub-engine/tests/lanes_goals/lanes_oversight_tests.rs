//! Acceptance tests of todo 7. Time is an injected clock: nothing sleeps.
use std::collections::HashMap;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use sqlx::SqlitePool;

use ferryx_hub_engine::lanes::oversight::*;
use ferryx_hub_engine::lanes::evidence::{
    self, Receipt, RemoteVerifier, ReportError, ReportInput, ReportKind, Reporter,
};
use ferryx_hub_engine::lanes::state::{insert_lane, set_pane, transition, LaneStatus};
use ferryx_hub_engine::supervisor::panel_contract::HealthKind;

const T0: i64 = 1_800_000_000_000;

struct FakeClock(AtomicI64);

impl ferryx_hub_engine::clock::Clock for FakeClock {
    fn now_ms(&self) -> i64 {
        self.0.load(Ordering::SeqCst)
    }
}

impl FakeClock {
    fn at_minute(&self, minute: i64) {
        self.0.store(T0 + minute * MINUTE_MS, Ordering::SeqCst);
    }
}

struct FixedStates(Mutex<LaneReading>);

#[async_trait]
impl LaneStates for FixedStates {
    async fn read(&self, lanes: &[LaneRef]) -> HashMap<String, LaneReading> {
        let reading = self.0.lock().unwrap().clone();
        lanes
            .iter()
            .map(|lane| (lane.key.clone(), reading.clone()))
            .collect()
    }
}

#[derive(Default)]
struct Recorded {
    reminders: Mutex<Vec<String>>,
    interrupts: Mutex<Vec<String>>,
}

#[async_trait]
impl OversightEffects for Recorded {
    async fn remind(&self, _lane: &LaneRef, text: &str) -> bool {
        self.reminders.lock().unwrap().push(text.to_owned());
        true
    }
    async fn interrupt(&self, lane: &LaneRef) {
        self.interrupts.lock().unwrap().push(lane.key.clone());
    }
}

/// Accepts exactly the receipts it was told the remote has.
struct Remote(Vec<Receipt>);

#[async_trait]
impl RemoteVerifier for Remote {
    async fn verify(&self, _cwd: &std::path::Path, receipt: &Receipt) -> bool {
        self.0.contains(receipt)
    }
}

async fn lane(pool: &SqlitePool, key: &str, pane: &str, cwd: &str) {
    insert_lane(pool, key, key, "lead", cwd, "file marker")
        .await
        .unwrap();
    transition(pool, key, LaneStatus::Working, Some("launched"))
        .await
        .unwrap();
    set_pane(pool, key, pane).await.unwrap();
}

fn worker(pane: &str) -> Reporter {
    Reporter {
        host_id: "local".into(),
        session_id: pane.into(),
    }
}

/// A supervisor goal in `run_state` whose lane is `ledger`.
async fn goal_of_ledger(pool: &SqlitePool, run_state: &str) {
    let identity = ferryx_hub_engine::supervisor::ensure_identity(pool, "owner")
        .await
        .unwrap();
    ferryx_hub_engine::supervisor::create_project(pool, &identity.supervisor_id, "repo", "git:repo")
        .await
        .unwrap();
    sqlx::query("INSERT INTO lane_goal(lane_key, updated_at) VALUES('ledger', 'now')")
        .execute(pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO supervisor_goals(goal_id, supervisor_id, project_id, lane_key,
                owner_principal, run_state, created_at, updated_at)
         SELECT ?, i.supervisor_id, p.project_id, 'ledger', i.owner_principal, ?, 'now', 'now'
           FROM supervisor_identity i
           JOIN supervisor_projects p ON p.supervisor_id = i.supervisor_id",
    )
    .bind(uuid::Uuid::new_v4().to_string())
    .bind(run_state)
    .execute(pool)
    .await
    .unwrap();
}

struct Rig {
    pool: SqlitePool,
    clock: Arc<FakeClock>,
    states: Arc<FixedStates>,
    effects: Arc<Recorded>,
    oversight: Oversight,
}

async fn rig(backend: Backend, state: AgentState) -> Rig {
    let pool = ferryx_hub_engine::storage::memory().await.unwrap();
    lane(&pool, "ledger", "pane-1", "/tmp").await;
    let clock = Arc::new(FakeClock(AtomicI64::new(T0)));
    let states = Arc::new(FixedStates(Mutex::new((backend, state).into())));
    let effects = Arc::new(Recorded::default());
    let oversight = Oversight::new(
        pool.clone(),
        ferryx_hub_engine::supervisor::SupervisorRuntime::of_test_thread(),
        clock.clone(),
        states.clone(),
        effects.clone(),
    );
    Rig {
        pool,
        clock,
        states,
        effects,
        oversight,
    }
}

impl Rig {
    /// The passes of a hub that opens the same database anew.
    fn restart(&mut self) {
        self.oversight = Oversight::new(
            self.pool.clone(),
            ferryx_hub_engine::supervisor::SupervisorRuntime::of_test_thread(),
            self.clock.clone(),
            self.states.clone(),
            self.effects.clone(),
        );
    }

    /// One pass per minute from `from` through `to`, inclusive.
    async fn minutes(&self, from: i64, to: i64) {
        for minute in from..=to {
            self.clock.at_minute(minute);
            self.oversight.tick().await.unwrap();
        }
    }

    fn reminders(&self) -> Vec<String> {
        self.effects.reminders.lock().unwrap().clone()
    }

    async fn events(&self, kind: &str) -> Vec<String> {
        sqlx::query_scalar(
            "SELECT body FROM lane_events WHERE lane_key = 'ledger' AND kind = ? ORDER BY id",
        )
        .bind(kind)
        .fetch_all(&self.pool)
        .await
        .unwrap()
    }
}

fn scratch(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "ferryx-oversight-{name}-{}-{}",
        std::process::id(),
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[tokio::test]
async fn a_restated_report_does_not_move_progress() {
    let dir = scratch("restated");
    let pool = ferryx_hub_engine::storage::memory().await.unwrap();
    lane(&pool, "ledger", "pane-1", dir.to_str().unwrap()).await;
    std::fs::write(dir.join("out.txt"), b"first").unwrap();
    let files = vec!["out.txt".to_owned()];
    let send = |text: &'static str, now: i64| {
        let pool = pool.clone();
        let files = files.clone();
        async move {
            let input = ReportInput {
                lane_key: "ledger",
                kind: ReportKind::Progress,
                text,
                files: &files,
                receipts: &[],
            };
            evidence::report(&pool, &worker("pane-1"), &Remote(vec![]), &input, now)
                .await
                .unwrap()
        }
    };

    let first = send("wrote out.txt", T0 + MINUTE_MS).await;
    assert_eq!(first.new_items, vec!["out.txt".to_owned()]);
    assert_eq!(first.last_progress_at_ms, T0 + MINUTE_MS);

    // Same bytes, new words: a restatement.
    let again = send("really made progress on out.txt", T0 + 5 * MINUTE_MS).await;
    assert!(again.new_items.is_empty());
    assert_eq!(again.repeated, vec!["out.txt".to_owned()]);
    assert_eq!(again.last_progress_at_ms, T0 + MINUTE_MS);

    // A report with no evidence at all moves nothing either.
    let bare = ReportInput {
        lane_key: "ledger",
        kind: ReportKind::Progress,
        text: "still going",
        files: &[],
        receipts: &[],
    };
    let bare = evidence::report(
        &pool,
        &worker("pane-1"),
        &Remote(vec![]),
        &bare,
        T0 + 6 * MINUTE_MS,
    )
    .await
    .unwrap();
    assert_eq!(bare.last_progress_at_ms, T0 + MINUTE_MS);

    std::fs::write(dir.join("out.txt"), b"second").unwrap();
    let changed = send("wrote out.txt", T0 + 9 * MINUTE_MS).await;
    assert_eq!(changed.new_items, vec!["out.txt".to_owned()]);
    assert_eq!(changed.last_progress_at_ms, T0 + 9 * MINUTE_MS);
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn an_unverifiable_receipt_is_not_progress() {
    let pool = ferryx_hub_engine::storage::memory().await.unwrap();
    lane(&pool, "ledger", "pane-1", "/tmp").await;
    let pushed = Receipt::Commit("abcdef1234567".into());
    let claimed = Receipt::Commit("1234567abcdef".into());
    let remote = Remote(vec![pushed.clone()]);

    let input = ReportInput {
        lane_key: "ledger",
        kind: ReportKind::Progress,
        text: "pushed",
        files: &[],
        receipts: std::slice::from_ref(&claimed),
    };
    let outcome = evidence::report(&pool, &worker("pane-1"), &remote, &input, T0 + MINUTE_MS)
        .await
        .unwrap();
    assert!(outcome.new_items.is_empty());
    assert_eq!(outcome.unverified, vec![claimed.identity()]);
    assert_eq!(
        outcome.last_progress_at_ms,
        T0 + MINUTE_MS,
        "the run starts at the report; nothing moved it"
    );

    // A tool-call id is not a receipt the hub can attest.
    let refused = Receipt::parse(&serde_json::json!({"toolCallId": "call_123"}));
    assert!(matches!(refused, Err(ReportError::Unattestable(_))));

    let input = ReportInput {
        lane_key: "ledger",
        kind: ReportKind::Progress,
        text: "pushed",
        files: &[],
        receipts: std::slice::from_ref(&pushed),
    };
    let verified = evidence::report(
        &pool,
        &worker("pane-1"),
        &remote,
        &input,
        T0 + 3 * MINUTE_MS,
    )
    .await
    .unwrap();
    assert_eq!(verified.new_items, vec![pushed.identity()]);
    assert_eq!(verified.last_progress_at_ms, T0 + 3 * MINUTE_MS);
}

#[tokio::test]
async fn a_report_from_another_lane_is_refused() {
    let pool = ferryx_hub_engine::storage::memory().await.unwrap();
    lane(&pool, "ledger", "pane-1", "/tmp").await;
    lane(&pool, "other", "pane-2", "/tmp").await;
    let input = ReportInput {
        lane_key: "ledger",
        kind: ReportKind::Progress,
        text: "not mine",
        files: &[],
        receipts: &[],
    };
    let refused = evidence::report(&pool, &worker("pane-2"), &Remote(vec![]), &input, T0).await;
    assert!(
        matches!(refused, Err(ReportError::NotLaneWorker { .. })),
        "{refused:?}"
    );
    let remote_host = Reporter {
        host_id: "host-b".into(),
        session_id: "pane-1".into(),
    };
    let refused = evidence::report(&pool, &remote_host, &Remote(vec![]), &input, T0).await;
    assert!(
        matches!(refused, Err(ReportError::NotLaneWorker { .. })),
        "{refused:?}"
    );
    let written: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM lane_reports")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(written, 0);
}

#[tokio::test]
async fn reminders_at_10_and_20_then_one_alert_at_40() {
    let rig = rig(Backend::Claude, AgentState::Idle).await;
    rig.minutes(0, 9).await;
    assert!(rig.reminders().is_empty());
    rig.minutes(10, 10).await;
    assert_eq!(rig.reminders(), vec![reminder_text("ledger", 10)]);
    rig.minutes(11, 39).await;
    assert_eq!(
        rig.reminders(),
        vec![reminder_text("ledger", 10), reminder_text("ledger", 20)]
    );
    assert!(rig.events(STALL_EVENT).await.is_empty());
    rig.minutes(40, 90).await;
    assert_eq!(rig.reminders().len(), 2);
    assert_eq!(rig.events(STALL_EVENT).await.len(), 1);
}

#[tokio::test]
async fn no_reminder_while_working_or_waiting_on_owner() {
    let rig = rig(Backend::Codex, AgentState::Working).await;
    rig.minutes(0, 30).await;
    assert!(
        rig.reminders().is_empty(),
        "a working agent is never nudged"
    );

    *rig.states.0.lock().unwrap() = (Backend::Codex, AgentState::AwaitingOwner).into();
    rig.minutes(31, 60).await;
    assert!(
        rig.reminders().is_empty(),
        "an agent asking the owner is never nudged"
    );
    assert!(
        rig.events(STALL_EVENT).await.is_empty(),
        "a lane waiting on the owner is not stalled"
    );

    // Idle again but its last report says it waits on the owner.
    let input = ReportInput {
        lane_key: "ledger",
        kind: ReportKind::Waiting,
        text: "need the owner's pick",
        files: &[],
        receipts: &[],
    };
    evidence::report(
        &rig.pool,
        &worker("pane-1"),
        &Remote(vec![]),
        &input,
        T0 + 61 * MINUTE_MS,
    )
    .await
    .unwrap();
    *rig.states.0.lock().unwrap() = (Backend::Codex, AgentState::Idle).into();
    rig.minutes(61, 120).await;
    assert!(rig.reminders().is_empty());
    assert!(rig.events(STALL_EVENT).await.is_empty());
}

#[tokio::test]
async fn a_quota_blocked_lane_is_silent_and_gets_exactly_one_lead_notice() {
    let rig = rig(Backend::Claude, AgentState::Idle).await;
    // The guard emits one notice when it first records the block; two more records are no-ops.
    for at in [1, 2, 3] {
        assert_eq!(
            ferryx_hub_engine::spend_guard::mark_quota_blocked(&rig.pool, "ledger", "429 usage limit", at)
                .await
                .unwrap(),
            at == 1,
        );
    }
    rig.minutes(0, 120).await;
    assert!(rig.reminders().is_empty(), "a blocked lane is never nudged");
    assert!(
        rig.events(STALL_EVENT).await.is_empty(),
        "a blocked lane is never stalled"
    );
    assert!(
        rig.events(OBSTACLE_EVENT).await.is_empty(),
        "a blocked lane is never held again"
    );
    let notices: Vec<String> =
        sqlx::query_scalar("SELECT body FROM lane_events WHERE lane_key = 'ledger' AND kind = ?")
            .bind(ferryx_hub_engine::spend_guard::QUOTA_NOTICE_EVENT)
            .fetch_all(&rig.pool)
            .await
            .unwrap();
    assert_eq!(notices.len(), 1, "exactly one lead notice");
}

#[tokio::test]
async fn a_lane_is_overseen_again_after_the_owners_resume() {
    let rig = rig(Backend::Claude, AgentState::Idle).await;
    ferryx_hub_engine::spend_guard::mark_quota_blocked(&rig.pool, "ledger", "Credit balance is too low", 1)
        .await
        .unwrap();
    rig.minutes(0, 60).await;
    assert!(rig.reminders().is_empty());
    assert!(ferryx_hub_engine::supervisor::owner_commands::resume(&rig.pool)
        .await
        .unwrap());
    rig.minutes(61, 120).await;
    assert!(!rig.reminders().is_empty(), "an idle lane is nudged again");
    assert!(!rig.events(STALL_EVENT).await.is_empty());
}

/// The time under a block counts toward nothing, whoever ends it: the owner's resume or a
/// correction that runs in the pane. A new [`Oversight`] reads the database during and after the
/// wait, as a restarted hub or another computer does.
#[tokio::test]
async fn the_wait_for_a_quota_is_not_spent_time() {
    for by_resume in [true, false] {
        let mut rig = rig(Backend::Claude, AgentState::Idle).await;
        goal_of_ledger(&rig.pool, "verifying").await;
        rig.minutes(0, 5).await;
        ferryx_hub_engine::spend_guard::mark_quota_blocked(
            &rig.pool,
            "ledger",
            "Credit balance is too low",
            T0 + 5 * MINUTE_MS,
        )
        .await
        .unwrap();
        rig.restart();
        rig.minutes(100, 300).await;
        let waiting = status(&rig.pool, "ledger", T0 + 300 * MINUTE_MS)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(waiting.deadline_at_ms, None);
        assert_eq!(
            waiting.wall,
            CeilingView::Known {
                used: 5,
                limit: 240
            }
        );
        if by_resume {
            assert!(ferryx_hub_engine::supervisor::owner_commands::resume(&rig.pool)
                .await
                .unwrap());
        } else {
            sqlx::query("UPDATE supervisor_goals SET run_state = 'running'")
                .execute(&rig.pool)
                .await
                .unwrap();
        }
        rig.restart();
        // Five quiet minutes passed before the block: the first reminder is due after five more.
        rig.minutes(301, 305).await;
        assert!(rig.reminders().is_empty(), "resume: {by_resume}");
        rig.minutes(306, 306).await;
        assert_eq!(rig.reminders().len(), 1, "resume: {by_resume}");
        rig.minutes(307, 335).await;
        assert!(rig.events(STALL_EVENT).await.is_empty());
        rig.minutes(336, 535).await;
        assert_eq!(rig.events(STALL_EVENT).await.len(), 1);
        assert!(rig.events(OBSTACLE_EVENT).await.is_empty());
        assert!(!ferryx_hub_engine::supervisor::hold::lane_held(&rig.pool, "ledger")
            .await
            .unwrap());
        // The time it really had still ends at the ceiling.
        rig.minutes(536, 536).await;
        assert_eq!(rig.events(OBSTACLE_EVENT).await.len(), 1);
        assert!(ferryx_hub_engine::supervisor::hold::lane_held(&rig.pool, "ledger")
            .await
            .unwrap());
    }
}

/// A report during the block neither restarts the clocks nor dates progress into the future.
#[tokio::test]
async fn a_report_under_a_quota_block_keeps_the_clocks_stopped() {
    let rig = rig(Backend::Claude, AgentState::Idle).await;
    rig.minutes(0, 5).await;
    ferryx_hub_engine::spend_guard::mark_quota_blocked(&rig.pool, "ledger", "429", T0 + 5 * MINUTE_MS)
        .await
        .unwrap();
    let mut conn = rig.pool.acquire().await.unwrap();
    note_report_in(
        &mut conn,
        "ledger",
        ReportKind::Progress,
        true,
        T0 + 200 * MINUTE_MS,
    )
    .await
    .unwrap();
    drop(conn);
    assert!(ferryx_hub_engine::supervisor::owner_commands::resume(&rig.pool)
        .await
        .unwrap());
    rig.minutes(301, 310).await;
    assert!(rig.reminders().is_empty());
    assert!(rig.events(OBSTACLE_EVENT).await.is_empty());
    rig.minutes(311, 311).await;
    assert_eq!(rig.reminders().len(), 1);
}

#[tokio::test]
async fn the_default_ceiling_holds_a_run_that_was_never_blocked() {
    let rig = rig(Backend::Claude, AgentState::Working).await;
    rig.minutes(0, DEFAULT_WALL_MINUTES - 1).await;
    assert!(rig.events(OBSTACLE_EVENT).await.is_empty());
    rig.minutes(DEFAULT_WALL_MINUTES, DEFAULT_WALL_MINUTES)
        .await;
    assert_eq!(rig.events(OBSTACLE_EVENT).await.len(), 1);
    assert!(ferryx_hub_engine::supervisor::hold::lane_held(&rig.pool, "ledger")
        .await
        .unwrap());
}

/// What can hold a run while its agent and its grading do nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Held {
    /// The owner's "stop".
    Stop,
    /// The owner paused every supervisor action.
    PauseAll,
    /// The owner paused the goal ("pause this session").
    GoalPause,
    /// The lane is held.
    LanePause,
    /// The quota of the lane is used up.
    Quota,
    /// Its check was refused (a limit, a fence, a missing agent) or failed.
    Check,
    /// Its review was refused.
    Review,
    /// It waits for its parts.
    Parts,
    /// Its goal is in this state, which neither runs nor is graded.
    Goal(&'static str),
    /// Its agent shows the owner a question, as this source tells.
    Question(StateSource),
    /// Its agent ended its turn at its own usage limit, as this source tells, which resets at this
    /// minute when the agent named one.
    AgentLimit(StateSource, Option<i64>),
    /// Codex ended its turn at its usage limit; it reports no failed turn and stays `working`.
    CodexLimit,
    /// Its agent ended its turn in an outage of its provider.
    Outage,
    /// Its pane cannot be read.
    Unreadable,
    /// No hub runs: the daemon is off, or the hub moves to another computer.
    HubOff,
}

impl Held {
    /// The state of the goal once nothing holds the run.
    fn freed(self) -> &'static str {
        match self {
            Self::Quota | Self::Check | Self::Review | Self::Parts => "verifying",
            _ => "running",
        }
    }

    async fn begin(self, rig: &Rig, minute: i64) {
        let run = |sql: &'static str| sqlx::query(sql).execute(&rig.pool);
        match self {
            Self::Stop => {
                run("INSERT INTO supervisor_stop(id, stopped_at) VALUES(1, 'now')")
                    .await
                    .unwrap();
            }
            Self::PauseAll => ferryx_hub_engine::control::set_paused(&rig.pool, true).await.unwrap(),
            Self::GoalPause => {
                ferryx_hub_engine::supervisor::ownership::set_paused(&rig.pool, &goal_id(rig).await, true)
                    .await
                    .unwrap();
            }
            Self::LanePause => {
                let runtime = ferryx_hub_engine::supervisor::SupervisorRuntime::of_test_thread();
                ferryx_hub_engine::lanes::pause::pause(&rig.pool, &runtime, "ledger", "session:lead")
                    .await
                    .unwrap();
            }
            Self::Quota => {
                let now = T0 + minute * MINUTE_MS;
                ferryx_hub_engine::spend_guard::mark_quota_blocked(&rig.pool, "ledger", "429", now)
                    .await
                    .unwrap();
            }
            Self::Check => {
                run("UPDATE supervisor_goals SET verify_judge_retry_at_ms = 1")
                    .await
                    .unwrap();
            }
            Self::Review => {
                let why = format!("{}fenced", ferryx_hub_engine::supervisor::run_queue::RUN_HELD);
                ferryx_hub_engine::lanes::guard::set_queued_reason(&rig.pool, "ledger", Some(&why))
                    .await
                    .unwrap();
            }
            Self::Parts => {
                insert_lane(&rig.pool, "part", "part", "lead", "/tmp", "")
                    .await
                    .unwrap();
                run("INSERT INTO lane_goal(lane_key, updated_at) VALUES('part', 'now')")
                    .await
                    .unwrap();
                run(
                    "INSERT INTO supervisor_goals(goal_id, supervisor_id, project_id, lane_key,
                            owner_principal, run_state, created_at, updated_at)
                     SELECT '00000000-0000-0000-0000-000000000001', supervisor_id, project_id,
                            'part', owner_principal, 'running', 'now', 'now'
                       FROM supervisor_goals",
                )
                .await
                .unwrap();
                run(
                    "INSERT INTO supervisor_goal_parts(child_goal_id, parent_goal_id, part_key,
                            position)
                     SELECT '00000000-0000-0000-0000-000000000001', goal_id, 'a', 0
                       FROM supervisor_goals WHERE lane_key = 'ledger'",
                )
                .await
                .unwrap();
            }
            Self::Goal(state) => set_goal(rig, state).await,
            Self::Question(source) => {
                *rig.states.0.lock().unwrap() = LaneReading {
                    source,
                    ..(Backend::Claude, AgentState::AwaitingOwner).into()
                };
            }
            Self::AgentLimit(source, reset_minute) => {
                *rig.states.0.lock().unwrap() = LaneReading {
                    source,
                    health: Some(HealthKind::Quota {
                        reset_at_ms: reset_minute.map(|minute| T0 + minute * MINUTE_MS),
                    }),
                    since_ms: Some(T0 + minute * MINUTE_MS),
                    ..(Backend::Claude, AgentState::Idle).into()
                };
            }
            Self::CodexLimit => {
                *rig.states.0.lock().unwrap() = LaneReading {
                    health: Some(HealthKind::Quota { reset_at_ms: None }),
                    since_ms: Some(T0),
                    fault_at_ms: Some(T0 + minute * MINUTE_MS),
                    ..(Backend::Codex, AgentState::Working).into()
                };
            }
            Self::Outage => {
                *rig.states.0.lock().unwrap() = LaneReading {
                    health: Some(HealthKind::UpstreamError { status: Some(529) }),
                    fault_at_ms: Some(T0 + minute * MINUTE_MS),
                    ..(Backend::Claude, AgentState::Idle).into()
                };
            }
            Self::Unreadable => {
                *rig.states.0.lock().unwrap() = (Backend::Unknown, AgentState::Unknown).into();
            }
            Self::HubOff => {}
        }
    }

    async fn end(self, rig: &Rig) {
        let run = |sql: &'static str| sqlx::query(sql).execute(&rig.pool);
        match self {
            Self::Stop | Self::Quota => {
                assert!(ferryx_hub_engine::supervisor::owner_commands::resume(&rig.pool)
                    .await
                    .unwrap());
            }
            Self::PauseAll => ferryx_hub_engine::control::set_paused(&rig.pool, false).await.unwrap(),
            Self::GoalPause => {
                ferryx_hub_engine::supervisor::ownership::set_paused(&rig.pool, &goal_id(rig).await, false)
                    .await
                    .unwrap();
            }
            Self::LanePause => {
                assert!(ferryx_hub_engine::lanes::pause::resume(&rig.pool, "ledger")
                    .await
                    .unwrap());
            }
            Self::Check => {
                run("UPDATE supervisor_goals SET verify_judge_retry_at_ms = NULL")
                    .await
                    .unwrap();
            }
            Self::Review => {
                ferryx_hub_engine::lanes::guard::set_queued_reason(&rig.pool, "ledger", None)
                    .await
                    .unwrap();
            }
            Self::Parts => {
                run("DELETE FROM supervisor_goal_parts").await.unwrap();
            }
            Self::Goal(_) => set_goal(rig, "running").await,
            // The reset alone lets the clocks go on.
            Self::AgentLimit(_, Some(_)) => {}
            Self::Question(_)
            | Self::AgentLimit(_, None)
            | Self::CodexLimit
            | Self::Outage
            | Self::Unreadable => {
                *rig.states.0.lock().unwrap() = (Backend::Claude, AgentState::Idle).into();
            }
            Self::HubOff => {}
        }
    }
}

async fn goal_id(rig: &Rig) -> String {
    sqlx::query_scalar("SELECT goal_id FROM supervisor_goals WHERE lane_key = 'ledger'")
        .fetch_one(&rig.pool)
        .await
        .unwrap()
}

async fn set_goal(rig: &Rig, run_state: &str) {
    sqlx::query("UPDATE supervisor_goals SET run_state = ? WHERE lane_key = 'ledger'")
        .bind(run_state)
        .execute(&rig.pool)
        .await
        .unwrap();
}

/// Five hours under any hold count toward nothing, and the time after it still does.
#[tokio::test]
async fn the_clocks_stand_still_under_every_hold() {
    for held in [
        Held::Stop,
        Held::PauseAll,
        Held::GoalPause,
        Held::LanePause,
        Held::Quota,
        Held::Check,
        Held::Review,
        Held::Parts,
        Held::Goal("ready"),
        Held::Goal("dispatching"),
        Held::Goal("waiting_children"),
        Held::Goal("waiting_event"),
        Held::Goal("awaiting_owner"),
        Held::Goal("paused"),
        Held::Goal("degraded"),
        Held::Goal("delivery_uncertain"),
        Held::Question(StateSource::TypedEvent),
        Held::Question(StateSource::Screen),
        Held::Question(StateSource::ObserveOnly),
        Held::AgentLimit(StateSource::TypedEvent, Some(306)),
        Held::AgentLimit(StateSource::TypedEvent, None),
        Held::AgentLimit(StateSource::Screen, None),
        Held::CodexLimit,
        Held::Outage,
        Held::Unreadable,
        Held::HubOff,
    ] {
        let mut rig = rig(Backend::Claude, AgentState::Idle).await;
        goal_of_ledger(&rig.pool, held.freed()).await;
        rig.minutes(0, 5).await;
        held.begin(&rig, 5).await;
        if held != Held::HubOff {
            rig.minutes(6, 305).await;
        }
        assert!(rig.reminders().is_empty(), "{held:?}");
        assert!(rig.events(STALL_EVENT).await.is_empty(), "{held:?}");
        assert!(rig.events(OBSTACLE_EVENT).await.is_empty(), "{held:?}");
        assert!(
            rig.effects.interrupts.lock().unwrap().is_empty(),
            "{held:?}"
        );
        held.end(&rig).await;
        rig.restart();
        // Five or six quiet minutes passed before the hold.
        rig.minutes(306, 309).await;
        assert!(rig.reminders().is_empty(), "{held:?}");
        rig.minutes(310, 315).await;
        assert_eq!(rig.reminders().len(), 1, "{held:?}");
        rig.minutes(316, 538).await;
        assert_eq!(rig.reminders().len(), 2, "{held:?}");
        assert_eq!(rig.events(STALL_EVENT).await.len(), 1, "{held:?}");
        assert!(rig.events(OBSTACLE_EVENT).await.is_empty(), "{held:?}");
        let lane_held = || ferryx_hub_engine::supervisor::hold::lane_held(&rig.pool, "ledger");
        assert!(!lane_held().await.unwrap(), "{held:?}");
        // The time it really had still ends at the ceiling.
        rig.minutes(539, 542).await;
        assert_eq!(rig.events(OBSTACLE_EVENT).await.len(), 1, "{held:?}");
        assert!(lane_held().await.unwrap(), "{held:?}");
    }
}

/// An earlier build counted a wait and held the lane at its ceiling. The first pass gives such a
/// lane back to its grading; one whose agent ran, or that a person held, stays held.
#[tokio::test]
async fn a_lane_held_at_the_ceiling_through_a_wait_is_released_once() {
    for (run_state, by, released) in [
        ("verifying", CEILING_HOLD, true),
        ("ready", CEILING_HOLD, true),
        ("running", CEILING_HOLD, false),
        ("verifying", "session:lead", false),
    ] {
        let rig = rig(Backend::Claude, AgentState::Idle).await;
        goal_of_ledger(&rig.pool, run_state).await;
        start_run(&rig.pool, "ledger", Ceilings::default(), T0)
            .await
            .unwrap();
        sqlx::query("UPDATE lane_oversight SET reminders_sent = 1, ceiling_reported = 1")
            .execute(&rig.pool)
            .await
            .unwrap();
        let hold = || async {
            let runtime = ferryx_hub_engine::supervisor::SupervisorRuntime::of_test_thread();
            ferryx_hub_engine::supervisor::hold::hold_lane(&rig.pool, &runtime, "ledger", by)
                .await
                .unwrap()
        };
        let lane_held = || ferryx_hub_engine::supervisor::hold::lane_held(&rig.pool, "ledger");
        assert!(hold().await);
        rig.minutes(300, 319).await;
        assert_eq!(!lane_held().await.unwrap(), released, "{run_state} {by}");
        assert!(rig.reminders().is_empty(), "{run_state} {by}");
        assert!(rig.events(OBSTACLE_EVENT).await.is_empty());
        // A later hold is real.
        assert_eq!(hold().await, released);
        rig.minutes(320, 340).await;
        assert!(lane_held().await.unwrap(), "{run_state} {by}");
    }
}

/// The block comes from the hub's own checks, so an agent that works on the goal in its pane is
/// watched; a goal that waits is not nagged.
#[tokio::test]
async fn a_quota_blocked_lane_is_watched_while_its_goal_runs() {
    for (run_state, watched) in [
        ("running", true),
        ("verifying", false),
        ("waiting_event", false),
    ] {
        let rig = rig(Backend::Claude, AgentState::Idle).await;
        goal_of_ledger(&rig.pool, run_state).await;
        ferryx_hub_engine::spend_guard::mark_quota_blocked(&rig.pool, "ledger", "Credit balance is too low", 1)
            .await
            .unwrap();
        rig.minutes(0, 40).await;
        assert_eq!(!rig.reminders().is_empty(), watched, "{run_state}");
        assert_eq!(
            !rig.events(STALL_EVENT).await.is_empty(),
            watched,
            "{run_state}"
        );
    }
}

#[tokio::test]
async fn an_observe_only_backend_gets_no_reminders() {
    for backend in [Backend::MhcEngine, Backend::Unknown] {
        let rig = rig(backend, AgentState::Idle).await;
        rig.minutes(0, 300).await;
        assert!(rig.reminders().is_empty(), "{backend:?}");
        assert!(rig.events(STALL_EVENT).await.is_empty(), "{backend:?}");
        assert!(rig.events(OBSTACLE_EVENT).await.is_empty(), "{backend:?}");
        assert!(!ferryx_hub_engine::supervisor::hold::lane_held(&rig.pool, "ledger")
            .await
            .unwrap());
        let shown = status(&rig.pool, "ledger", T0 + 300 * MINUTE_MS)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(shown.mode, "observe_only", "{backend:?}");
        assert_eq!(shown.deadline_at_ms, None);
    }
}

#[tokio::test]
async fn the_wall_ceiling_holds_the_lane() {
    let rig = rig(Backend::MhcPane, AgentState::Working).await;
    start_run(
        &rig.pool,
        "ledger",
        Ceilings {
            wall_minutes: Some(30),
            tokens: None,
            cost_micros: None,
        },
        T0,
    )
    .await
    .unwrap();
    rig.minutes(0, 29).await;
    assert!(!ferryx_hub_engine::supervisor::hold::lane_held(&rig.pool, "ledger")
        .await
        .unwrap());
    rig.minutes(30, 30).await;
    assert!(ferryx_hub_engine::supervisor::hold::lane_held(&rig.pool, "ledger")
        .await
        .unwrap());
    assert_eq!(rig.events(OBSTACLE_EVENT).await.len(), 1);
    assert_eq!(
        *rig.effects.interrupts.lock().unwrap(),
        vec!["ledger".to_owned()]
    );
    // Held: nothing more is sent, and later passes never release it.
    *rig.states.0.lock().unwrap() = (Backend::MhcPane, AgentState::Idle).into();
    rig.minutes(31, 120).await;
    assert!(rig.reminders().is_empty());
    assert_eq!(rig.events(OBSTACLE_EVENT).await.len(), 1);
    assert!(ferryx_hub_engine::supervisor::hold::lane_held(&rig.pool, "ledger")
        .await
        .unwrap());
}

#[tokio::test]
async fn an_observe_only_backend_never_auto_answers_or_holds() {
    for backend in [Backend::MhcEngine, Backend::Unknown] {
        assert!(!backend.typed_events(), "{backend:?}");
        let rig = rig(backend, AgentState::Idle).await;
        rig.minutes(0, 300).await;
        assert!(rig.reminders().is_empty(), "{backend:?}");
        assert!(rig.events(STALL_EVENT).await.is_empty(), "{backend:?}");
        assert!(rig.events(OBSTACLE_EVENT).await.is_empty(), "{backend:?}");
        let shown = status(&rig.pool, "ledger", T0 + 300 * MINUTE_MS)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(shown.mode, "observe_only", "{backend:?}");
    }
}

#[tokio::test]
async fn an_unknown_cost_is_reported_unknown() {
    let rig = rig(Backend::Claude, AgentState::Working).await;
    start_run(
        &rig.pool,
        "ledger",
        Ceilings {
            wall_minutes: None,
            tokens: Some(1_000),
            cost_micros: Some(5_000_000),
        },
        T0,
    )
    .await
    .unwrap();
    let shown = status(&rig.pool, "ledger", T0).await.unwrap().unwrap();
    assert_eq!(shown.cost_micros, CeilingView::Unknown { limit: 5_000_000 });
    assert_eq!(shown.tokens, CeilingView::Unknown { limit: 1_000 });
    assert_eq!(shown.wall, CeilingView::Off);

    // Tokens known, cost left out of the record: cost stays unknown, never "under".
    record_usage(&rig.pool, "ledger", Some(10), None, T0)
        .await
        .unwrap();
    let shown = status(&rig.pool, "ledger", T0).await.unwrap().unwrap();
    assert_eq!(
        shown.tokens,
        CeilingView::Known {
            used: 10,
            limit: 1_000
        }
    );
    assert_eq!(shown.cost_micros, CeilingView::Unknown { limit: 5_000_000 });
    rig.minutes(0, 5).await;
    assert!(!ferryx_hub_engine::supervisor::hold::lane_held(&rig.pool, "ledger")
        .await
        .unwrap());

    // Once a record leaves the cost out, a later known cost does not make the total known.
    record_usage(&rig.pool, "ledger", Some(10), Some(9_000_000), T0)
        .await
        .unwrap();
    let shown = status(&rig.pool, "ledger", T0).await.unwrap().unwrap();
    assert_eq!(shown.cost_micros, CeilingView::Unknown { limit: 5_000_000 });
}

struct CountingStates {
    calls: std::sync::atomic::AtomicUsize,
    state: Mutex<(Backend, AgentState)>,
}

#[async_trait::async_trait]
impl LaneStates for CountingStates {
    async fn read(&self, lanes: &[LaneRef]) -> HashMap<String, LaneReading> {
        self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let value = *self.state.lock().unwrap();
        lanes
            .iter()
            .map(|lane| (lane.key.clone(), value.into()))
            .collect()
    }
}

#[tokio::test]
async fn steady_state_oversight_ticks_write_zero_wal_bytes_and_skip_empty_fleet_reads() {
    let dir = std::env::temp_dir().join(format!(
        "ferryx-oversight-wal-{}-{}",
        std::process::id(),
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let db = dir.join("hub.sqlite");
    let wal = dir.join("hub.sqlite-wal");
    let pool = ferryx_hub_engine::storage::connect(&db).await.unwrap();
    let clock = Arc::new(FakeClock(std::sync::atomic::AtomicI64::new(T0)));
    let states = Arc::new(CountingStates {
        calls: std::sync::atomic::AtomicUsize::new(0),
        state: Mutex::new((Backend::MhcPane, AgentState::Working)),
    });
    let effects = Arc::new(Recorded::default());
    let oversight = Oversight::new(
        pool.clone(),
        ferryx_hub_engine::supervisor::SupervisorRuntime::of_test_thread(),
        clock.clone(),
        states.clone(),
        effects,
    );

    // With zero open lanes, tick skips fleet state reads completely.
    assert_eq!(oversight.tick().await.unwrap(), None);
    assert_eq!(states.calls.load(std::sync::atomic::Ordering::SeqCst), 0);

    // Seed one working lane; the first tick initializes its row and deadline.
    insert_lane(&pool, "steady", "Steady", "lead", "/repo", "")
        .await
        .unwrap();
    transition(&pool, "steady", LaneStatus::Working, Some("launched"))
        .await
        .unwrap();
    set_pane(&pool, "steady", "p-1").await.unwrap();
    assert!(oversight.tick().await.unwrap().is_some());
    let wal_after_init = std::fs::metadata(&wal).map(|m| m.len()).unwrap_or(0);

    // 50 unchanged ticks within the first quiet window must produce zero additional WAL bytes.
    for step in 1..=50 {
        clock
            .0
            .store(T0 + step * 1000, std::sync::atomic::Ordering::SeqCst);
        assert!(oversight.tick().await.unwrap().is_some());
    }
    let wal_after_steady = std::fs::metadata(&wal).map(|m| m.len()).unwrap_or(0);
    assert_eq!(
        wal_after_steady, wal_after_init,
        "steady-state oversight passes must not rewrite lane_oversight"
    );

    ferryx_hub_engine::storage::close_fully(&pool).await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn overdue_oversight_deadline_clamps_to_retry_floor_instead_of_minute_poll() {
    use std::time::Duration;
    assert_eq!(
        super::tick::next_oversight_wait(Some(T0 - 5_000), T0),
        Duration::from_millis(50),
        "overdue deadline (at < now_ms) must retry in 50ms rather than sleeping 60s"
    );
    assert_eq!(
        super::tick::next_oversight_wait(Some(T0), T0),
        Duration::from_millis(50)
    );
    assert_eq!(
        super::tick::next_oversight_wait(Some(T0 + 12_000), T0),
        Duration::from_secs(12)
    );
    assert_eq!(
        super::tick::next_oversight_wait(None, T0),
        Duration::from_secs(60)
    );
}

/// A paired-host lane is overseen like a local one, from the typed provider state its host
/// forwards: reminders while idle, one stall alert, and the ceiling hold with a stop on that host.
#[tokio::test]
async fn a_paired_host_lane_gets_reminders_alerts_and_holds_from_typed_state() {
    let idle = rig(Backend::PairedHost, AgentState::Idle).await;
    idle.minutes(0, 45).await;
    assert_eq!(
        idle.reminders(),
        vec![reminder_text("ledger", 10), reminder_text("ledger", 20)]
    );
    assert_eq!(idle.events(STALL_EVENT).await.len(), 1);
    let shown = status(&idle.pool, "ledger", T0 + 45 * MINUTE_MS)
        .await
        .unwrap()
        .unwrap();
    assert_eq!((shown.backend, shown.mode), (Backend::PairedHost, "active"));

    let held = rig(Backend::PairedHost, AgentState::Working).await;
    start_run(
        &held.pool,
        "ledger",
        Ceilings {
            wall_minutes: Some(30),
            tokens: None,
            cost_micros: None,
        },
        T0,
    )
    .await
    .unwrap();
    held.minutes(0, 30).await;
    assert!(ferryx_hub_engine::supervisor::hold::lane_held(&held.pool, "ledger")
        .await
        .unwrap());
    assert_eq!(
        *held.effects.interrupts.lock().unwrap(),
        vec!["ledger".to_owned()]
    );
}

/// Only a paired host pane's typed provider state is acted on; its screen never is, and a pane
/// running no coding agent is not a paired lane backend.
#[test]
fn a_paired_host_pane_is_typed_only_from_provider_events() {
    let typed = serde_json::json!({"agent": "claude", "state": "idle", "stateSource": "provider", "eventSequence": 4});
    let reading = super::tick::reading_of(&typed, "far", "pane-9");
    assert_eq!(
        (reading.backend, reading.source),
        (Backend::PairedHost, StateSource::TypedEvent)
    );
    let screen = serde_json::json!({"agent": "claude", "state": "idle", "stateSource": "screen"});
    assert_eq!(
        super::tick::reading_of(&screen, "far", "pane-9").source,
        StateSource::Screen
    );
    let shell = serde_json::json!({"agent": "bash", "state": "idle", "stateSource": "provider", "eventSequence": 1});
    assert_eq!(
        super::tick::reading_of(&shell, "far", "pane-9").backend,
        Backend::Unknown
    );
}

/// A limit that names no reset and that nobody resumes ends in one alert to the lead.
#[tokio::test]
async fn a_limit_nobody_resumes_is_told_in_the_end() {
    let rig = rig(Backend::MhcPane, AgentState::Idle).await;
    *rig.states.0.lock().unwrap() = LaneReading {
        health: Some(HealthKind::Quota { reset_at_ms: None }),
        fault_at_ms: Some(T0),
        ..(Backend::MhcPane, AgentState::Idle).into()
    };
    rig.minutes(0, 360).await;
    assert!(rig.reminders().is_empty());
    assert!(rig.events(STALL_EVENT).await.is_empty());
    rig.minutes(361, 460).await;
    assert_eq!(rig.events(STALL_EVENT).await.len(), 1);
    assert!(rig.events(OBSTACLE_EVENT).await.is_empty());
}

/// A turn that recovery started in an outage runs without a fault. It does not end at the ceiling
/// while recovery has the pane. An open incident of the same computer that names only another pane,
/// or does not name this one any more, holds nothing.
#[tokio::test]
async fn the_ceiling_does_not_end_a_run_that_recovery_is_retrying() {
    for (session, retried) in [("local:pane-1", true), ("local:pane-2", false)] {
        let rig = rig(Backend::Claude, AgentState::Working).await;
        rig.minutes(0, 230).await;
        sqlx::query(
            "INSERT INTO supervisor_actions(incident_key, session_ref, kind, summary, basis,
                    evidence_json, live, created_at, updated_at)
             VALUES('recovery:upstream:local:g0', ?1, 'retried', '', '',
                    json_array(json_object('kind', 'session', 'id', ?1)), 1, 1, 1)",
        )
        .bind(session)
        .execute(&rig.pool)
        .await
        .unwrap();
        rig.minutes(231, 280).await;
        let lane_held = || ferryx_hub_engine::supervisor::hold::lane_held(&rig.pool, "ledger");
        assert_eq!(!lane_held().await.unwrap(), retried, "{session}");
        // The pane works again; the incident stays open for another one.
        sqlx::query(
            "UPDATE supervisor_actions
                SET evidence_json =
                    json_array(json_object('kind', 'session', 'id', 'local:pane-2'))",
        )
        .execute(&rig.pool)
        .await
        .unwrap();
        rig.minutes(281, 288).await;
        assert_eq!(!lane_held().await.unwrap(), retried, "{session}");
        // The minutes it worked still count.
        rig.minutes(289, 292).await;
        assert!(lane_held().await.unwrap(), "{session}");
        assert_eq!(rig.events(OBSTACLE_EVENT).await.len(), 1, "{session}");
    }
}

/// A pane's own usage limit or outage is read from its fleet entry. It holds the pane whatever
/// state is listed, until the reset or for a bounded time when none is named.
#[test]
fn a_pane_reading_carries_its_provider_fault() {
    let read = |state: &str, health: serde_json::Value| {
        let pane = serde_json::json!({
            "agent": "codex", "state": state, "stateSource": "provider", "eventSequence": 4,
            "health": health, "faultAtMs": T0,
        });
        super::tick::reading_of(&pane, "local", "pane-9")
    };
    let limit = serde_json::json!({"type": "quota", "resetAtMs": T0});
    let unnamed = serde_json::json!({"type": "quota", "resetAtMs": null});
    let outage = serde_json::json!({"type": "upstreamError", "status": 529});
    let healthy = serde_json::json!({"type": "healthy"});
    let bound = T0 + 360 * MINUTE_MS;
    for state in ["idle", "working"] {
        assert!(read(state, limit.clone()).waits_for_provider(T0 - 1));
        assert!(!read(state, limit.clone()).waits_for_provider(T0));
        for fault in [&unnamed, &outage] {
            assert!(read(state, fault.clone()).waits_for_provider(bound - 1));
            assert!(!read(state, fault.clone()).waits_for_provider(bound));
        }
        assert!(!read(state, healthy.clone()).waits_for_provider(T0));
    }
}

/// The stuck rule's fingerprint of a paired-host worktree is read with git on that host; an
/// unreachable host gives none, which is never stuck.
#[tokio::test]
async fn a_paired_host_worktree_fingerprint_is_read_on_its_host() {
    use ferryx_hub_engine::paired_lane::{fake::FakeHost, scoped};
    let host = Arc::new(FakeHost::default());
    host.answer("git rev-parse HEAD", 0, "abc\n");
    host.answer("git status --porcelain=v1 -z --untracked-files=all", 0, "");
    let first = scoped(
        host.clone(),
        super::tick::remote_fingerprint("far", "/srv/tree"),
    )
    .await;
    assert!(first.is_some());
    host.answer(
        "git status --porcelain=v1 -z --untracked-files=all",
        0,
        " M a.rs\0",
    );
    let changed = scoped(
        host.clone(),
        super::tick::remote_fingerprint("far", "/srv/tree"),
    )
    .await;
    assert!(changed.is_some() && changed != first);
    host.set_offline("far", Some("relay down"));
    assert_eq!(
        scoped(host, super::tick::remote_fingerprint("far", "/srv/tree")).await,
        None
    );
}
