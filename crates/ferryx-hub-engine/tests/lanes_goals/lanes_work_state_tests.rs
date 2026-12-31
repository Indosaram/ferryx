//! A goal's lane shows the goal's work: pauses, held time, ceilings and dead panes go through the
//! work store. Time is an injected clock: nothing sleeps.
use std::collections::HashMap;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use sqlx::SqlitePool;

use ferryx_hub_core::goals::contract::RequirementSpec;
use ferryx_hub_core::goals::types::GoalMode;
use ferryx_hub_core::storage::WriteTx;
use ferryx_hub_core::supervisor::delivery::Revocations;
use ferryx_hub_engine::lanes::oversight::*;
use ferryx_hub_engine::lanes::pause;
use ferryx_hub_engine::lanes::reconcile::{reconcile_open_lanes, LaneProbe};
use ferryx_hub_engine::lanes::state::{insert_lane, set_pane, transition, LaneStatus};
use ferryx_hub_engine::supervisor::{
    create_project, ensure_identity, AdmitRequest, BoundSession, ChannelProvider, ExecutionKind,
    ExecutionTarget, SupervisorRuntime,
};
use ferryx_hub_work::store::{self, Context, NewGoal};
use ferryx_hub_work::{testkit, BlockKind, Command, Phase, Work};

const MINUTE_MS: i64 = 60_000;
const T0: i64 = 1_800_000_000_000;

struct FakeClock(AtomicI64);

impl ferryx_hub_engine::clock::Clock for FakeClock {
    fn now_ms(&self) -> i64 {
        self.0.load(Ordering::SeqCst)
    }
}

struct FixedStates(Mutex<(Backend, AgentState)>);

#[async_trait]
impl LaneStates for FixedStates {
    async fn read(&self, lanes: &[LaneRef]) -> HashMap<String, LaneReading> {
        let reading: LaneReading = (*self.0.lock().unwrap()).into();
        lanes
            .iter()
            .map(|lane| (lane.key.clone(), reading.clone()))
            .collect()
    }
}

/// Every message oversight sends to a pane.
#[derive(Default)]
struct Sent(Mutex<Vec<String>>);

#[async_trait]
impl OversightEffects for Sent {
    async fn remind(&self, lane: &LaneRef, _text: &str) -> bool {
        self.0.lock().unwrap().push(format!("remind {}", lane.key));
        true
    }
    async fn interrupt(&self, lane: &LaneRef) {
        self.0.lock().unwrap().push(format!("stop {}", lane.key));
    }
}

/// A probe that answers `alive` and records what it was asked about.
struct Probe {
    alive: bool,
    asked: Mutex<Vec<(Option<String>, String)>>,
}

impl Probe {
    fn new(alive: bool) -> Self {
        Self {
            alive,
            asked: Mutex::default(),
        }
    }
}

#[async_trait]
impl LaneProbe for Probe {
    async fn alive(
        &self,
        host: Option<&str>,
        session: &str,
    ) -> ferryx_hub_engine::error::Result<bool> {
        self.asked
            .lock()
            .unwrap()
            .push((host.map(str::to_owned), session.to_owned()));
        Ok(self.alive)
    }
}

struct Rig {
    pool: SqlitePool,
    clock: Arc<FakeClock>,
    states: Arc<FixedStates>,
    sent: Arc<Sent>,
    oversight: Oversight,
}

impl Rig {
    async fn new(backend: Backend, state: AgentState) -> Self {
        let pool = ferryx_hub_engine::storage::memory().await.unwrap();
        let clock = Arc::new(FakeClock(AtomicI64::new(T0)));
        let states = Arc::new(FixedStates(Mutex::new((backend, state))));
        let sent = Arc::new(Sent::default());
        let oversight = Oversight::new(
            pool.clone(),
            SupervisorRuntime::of_test_thread(),
            clock.clone(),
            states.clone(),
            sent.clone(),
        );
        Self {
            pool,
            clock,
            states,
            sent,
            oversight,
        }
    }

    async fn minutes(&self, from: i64, to: i64) {
        for minute in from..=to {
            self.clock
                .0
                .store(T0 + minute * MINUTE_MS, Ordering::SeqCst);
            self.oversight.tick().await.unwrap();
        }
    }

    fn sent(&self) -> Vec<String> {
        self.sent.0.lock().unwrap().clone()
    }

    /// Admits a goal and returns its id and lane key.
    async fn admit(&self, session: Option<(&str, &str)>, observed: bool) -> (String, String) {
        let identity = ensure_identity(&self.pool, "owner").await.unwrap();
        let project = create_project(
            &self.pool,
            &identity.supervisor_id,
            "ferryx",
            "github.com/x/ferryx",
        )
        .await
        .unwrap();
        let goal = uuid::Uuid::new_v4();
        let session = session.map(|(host, session)| BoundSession {
            host_id: host.to_owned(),
            session_id: session.to_owned(),
        });
        let request = AdmitRequest {
            supervisor_id: identity.supervisor_id,
            owner_principal: "owner".to_owned(),
            source_adapter: ChannelProvider::CLI,
            source_message_id: goal.to_string(),
            body: "body".to_owned(),
            project_id: project.project_id,
            channel_binding_id: None,
            target: ExecutionTarget {
                kind: ExecutionKind::Pty,
                host_id: session
                    .as_ref()
                    .map_or_else(|| "local".to_owned(), |s| s.host_id.clone()),
            },
            title: "title".to_owned(),
            cwd: "/tmp".to_owned(),
            instruction: "do it".to_owned(),
            requirements: vec![RequirementSpec {
                id: "r1".to_owned(),
                text: "it works".to_owned(),
                verifier: "owner".to_owned(),
            }],
            mode: GoalMode::Full,
            turn_limit: 2,
            operation_grant: Vec::new(),
        };
        let new = NewGoal {
            request: &request,
            goal_id: goal,
            source_message_id: &request.source_message_id,
            done_signals: "[]",
            session: session.as_ref(),
            observed,
            blocks: Vec::new(),
        };
        let revocations = Revocations::default();
        let mut tx = self.pool.begin_write().await.unwrap();
        let (receipt, _) = store::admit_in(&mut tx, &context(&revocations), &new)
            .await
            .unwrap();
        tx.commit().await.unwrap();
        (receipt.goal_id, receipt.lane_key)
    }

    /// A goal whose worker runs.
    async fn running(&self) -> (String, String) {
        let (goal, lane) = self.admit(None, false).await;
        testkit::put(&self.pool, &goal, Phase::Running, &[])
            .await
            .unwrap();
        (goal, lane)
    }

    async fn command(&self, goal: &str, command: Command) {
        let revocations = Revocations::default();
        store::apply(&self.pool, &context(&revocations), goal, command)
            .await
            .unwrap();
    }

    async fn work(&self, goal: &str) -> Work {
        let mut conn = self.pool.acquire().await.unwrap();
        store::load(&mut conn, goal).await.unwrap()
    }

    async fn pause(&self, lane: &str) -> bool {
        pause::pause(
            &self.pool,
            &SupervisorRuntime::of_test_thread(),
            lane,
            "session:lead",
        )
        .await
        .unwrap()
    }

    async fn lane_status(&self, lane: &str) -> String {
        sqlx::query_scalar("SELECT status FROM lanes WHERE key = ?")
            .bind(lane)
            .fetch_one(&self.pool)
            .await
            .unwrap()
    }

    async fn count(&self, sql: &str) -> i64 {
        sqlx::query_scalar(sql).fetch_one(&self.pool).await.unwrap()
    }

    async fn used_minutes(&self, lane: &str, minute: i64) -> i64 {
        let shown = status(&self.pool, lane, T0 + minute * MINUTE_MS)
            .await
            .unwrap()
            .unwrap();
        match shown.wall {
            CeilingView::Known { used, .. } => used,
            other => panic!("no wall clock: {other:?}"),
        }
    }
}

fn context(revocations: &Revocations) -> Context<'_> {
    Context {
        revocations,
        now_ms: chrono::Utc::now().timestamp_millis(),
        delivery: None,
    }
}

#[tokio::test]
async fn pausing_a_handed_over_goal_sends_nothing_to_its_pane() {
    let rig = Rig::new(Backend::MhcPane, AgentState::Idle).await;
    let (goal, lane) = rig.admit(Some(("local", "owners-pane")), true).await;

    assert!(rig.pause(&lane).await);
    rig.minutes(0, 300).await;
    let probe = Probe::new(true);
    reconcile_open_lanes(&rig.pool, &probe, None).await.unwrap();

    assert_eq!(rig.sent().len(), 0, "{:?}", rig.sent());
    assert_eq!(rig.lane_status(&lane).await, "blocked");
    assert!(rig.work(&goal).await.has_block(BlockKind::OwnerPause));
}

#[tokio::test]
async fn a_handed_over_session_at_its_ceiling_is_held_and_not_stopped() {
    let rig = Rig::new(Backend::MhcPane, AgentState::Working).await;
    let (goal, lane) = rig.admit(Some(("local", "owners-pane")), true).await;

    rig.minutes(0, DEFAULT_WALL_MINUTES).await;

    assert!(rig.work(&goal).await.has_block(BlockKind::CeilingPause));
    assert!(pause::is_paused(&rig.pool, &lane).await.unwrap());
    assert_eq!(rig.sent().len(), 0, "{:?}", rig.sent());
}

#[tokio::test]
async fn a_lane_at_its_ceiling_is_paused_once_and_goes_on_in_its_phase() {
    let rig = Rig::new(Backend::MhcPane, AgentState::Working).await;
    let (goal, lane) = rig.running().await;

    rig.minutes(0, DEFAULT_WALL_MINUTES + 60).await;

    let held = rig.work(&goal).await;
    assert!(held.has_block(BlockKind::CeilingPause));
    assert_eq!((held.phase, held.run_state()), (Phase::Running, "paused"));
    assert_eq!(rig.lane_status(&lane).await, "blocked");
    assert_eq!(rig.sent(), vec![format!("stop {lane}")]);
    assert_eq!(
        rig.count("SELECT COUNT(*) FROM lane_events WHERE kind = 'lane_obstacle'")
            .await,
        1
    );
    assert_eq!(rig.count("SELECT COUNT(*) FROM work_outbox").await, 1);
    assert_eq!(rig.count("SELECT COUNT(*) FROM lane_pauses").await, 0);

    assert!(pause::resume(&rig.pool, &lane).await.unwrap());
    let released = rig.work(&goal).await;
    assert_eq!(
        (released.phase, released.run_state()),
        (Phase::Running, "running")
    );
    assert_eq!(rig.lane_status(&lane).await, "working");
}

/// The same waits, once as blocks of a goal and once as a lane without a goal sees them (its own
/// pause, a pane that cannot be read, a pause of everything): both runs spend the same time.
#[tokio::test]
async fn open_blocks_hold_a_run_for_as_long_as_the_old_conditions_did() {
    let goal_rig = Rig::new(Backend::Claude, AgentState::Idle).await;
    let (goal, lane) = goal_rig.running().await;
    let old = Rig::new(Backend::Claude, AgentState::Idle).await;
    insert_lane(&old.pool, "plain", "plain", "lead", "/tmp", "")
        .await
        .unwrap();
    transition(&old.pool, "plain", LaneStatus::Working, Some("launched"))
        .await
        .unwrap();
    set_pane(&old.pool, "plain", "pane").await.unwrap();
    let block = |kind, open| {
        if open {
            Command::OpenBlock {
                kind,
                reference: None,
            }
        } else {
            Command::CloseBlock {
                kind,
                reference: None,
            }
        }
    };

    goal_rig.minutes(0, 9).await;
    old.minutes(0, 9).await;
    // Pause, minutes 10 to 30.
    assert!(goal_rig.pause(&lane).await);
    assert!(old.pause("plain").await);
    goal_rig.minutes(10, 29).await;
    old.minutes(10, 29).await;
    assert!(pause::resume(&goal_rig.pool, &lane).await.unwrap());
    assert!(pause::resume(&old.pool, "plain").await.unwrap());
    goal_rig.minutes(30, 49).await;
    old.minutes(30, 49).await;
    // Host lost, minutes 50 to 70.
    goal_rig
        .command(&goal, block(BlockKind::HostUnreachable, true))
        .await;
    *old.states.0.lock().unwrap() = (Backend::Unknown, AgentState::Unknown);
    goal_rig.minutes(50, 69).await;
    old.minutes(50, 69).await;
    goal_rig
        .command(&goal, block(BlockKind::HostUnreachable, false))
        .await;
    *old.states.0.lock().unwrap() = (Backend::Claude, AgentState::Idle);
    goal_rig.minutes(70, 89).await;
    old.minutes(70, 89).await;
    // No capacity, minutes 90 to 120.
    goal_rig
        .command(&goal, block(BlockKind::Capacity, true))
        .await;
    ferryx_hub_engine::control::set_paused(&old.pool, true)
        .await
        .unwrap();
    goal_rig.minutes(90, 119).await;
    old.minutes(90, 119).await;
    goal_rig
        .command(&goal, block(BlockKind::Capacity, false))
        .await;
    ferryx_hub_engine::control::set_paused(&old.pool, false)
        .await
        .unwrap();
    goal_rig.minutes(120, 130).await;
    old.minutes(120, 130).await;

    // 130 minutes, 20 + 20 + 30 of them held.
    assert_eq!(old.used_minutes("plain", 130).await, 60);
    assert_eq!(goal_rig.used_minutes(&lane, 130).await, 60);
}

#[tokio::test]
async fn a_pane_that_dies_under_the_owners_pause_ends_its_run_and_starts_nothing() {
    let rig = Rig::new(Backend::Claude, AgentState::Idle).await;
    let (goal, lane) = rig.running().await;
    assert!(rig.pause(&lane).await);

    let report = reconcile_open_lanes(&rig.pool, &Probe::new(false), None)
        .await
        .unwrap();

    assert_eq!(report.lost, 1);
    // Nobody can call the lost run failed: its end is recorded and the owner says what arrived.
    let ended = rig.work(&goal).await;
    assert!(ended.run.is_none());
    assert!(ended.has_block(BlockKind::OwnerPause));
    assert!(ended.has_block(BlockKind::UnknownSend));
    assert_eq!(rig.lane_status(&lane).await, "blocked");
    let mut conn = rig.pool.acquire().await.unwrap();
    assert!(store::runnable(&mut conn, T0).await.unwrap().is_empty());
    drop(conn);
    // A second pass finds the end recorded and reports nothing again.
    let again = reconcile_open_lanes(&rig.pool, &Probe::new(false), None)
        .await
        .unwrap();
    assert_eq!(again.lost, 0);
}

#[tokio::test]
async fn a_handed_over_session_that_ended_on_a_paired_host_is_reported_to_its_goal() {
    let rig = Rig::new(Backend::Claude, AgentState::Idle).await;
    let (goal, lane) = rig.admit(Some(("box", "owners-pane")), true).await;
    let probe = Probe::new(false);

    reconcile_open_lanes(&rig.pool, &probe, None).await.unwrap();

    assert_eq!(
        *probe.asked.lock().unwrap(),
        vec![(Some("box".to_owned()), "owners-pane".to_owned())]
    );
    let work = rig.work(&goal).await;
    assert_eq!(work.phase, Phase::Checking);
    assert!(work.has_block(BlockKind::OwnerDecision));
    assert_eq!(rig.lane_status(&lane).await, "blocked");
}

/// The conversion leaves a lane's old status on a goal that goes on; the goal decides.
#[tokio::test]
async fn a_lane_that_failed_before_the_conversion_follows_its_goal() {
    let rig = Rig::new(Backend::Claude, AgentState::Idle).await;
    let (goal, lane) = rig.running().await;
    sqlx::query("UPDATE lanes SET status = 'failed' WHERE key = ?")
        .bind(&lane)
        .execute(&rig.pool)
        .await
        .unwrap();

    rig.minutes(0, 10).await;
    assert_eq!(rig.sent(), vec![format!("remind {lane}")]);
    reconcile_open_lanes(&rig.pool, &Probe::new(false), None)
        .await
        .unwrap();

    let ended = rig.work(&goal).await;
    assert!(ended.run.is_none());
    assert!(ended.has_block(BlockKind::UnknownSend));
    assert_eq!(rig.lane_status(&lane).await, "blocked");
}

#[tokio::test]
async fn a_goals_lane_takes_no_legacy_transition_and_no_stale_pause_row() {
    let rig = Rig::new(Backend::Claude, AgentState::Idle).await;
    let (_, lane) = rig.running().await;
    sqlx::query(
        "INSERT INTO lane_pauses(lane_key, paused_at, paused_by) VALUES(?, 'then', 'session:lead')",
    )
    .bind(&lane)
    .execute(&rig.pool)
    .await
    .unwrap();

    let refused = transition(&rig.pool, &lane, LaneStatus::Failed, Some("legacy")).await;

    assert!(refused.is_err());
    assert_eq!(rig.lane_status(&lane).await, "working");
    assert!(!pause::is_paused(&rig.pool, &lane).await.unwrap());
}

#[tokio::test]
async fn a_lane_move_and_its_history_commit_together() {
    let pool = ferryx_hub_engine::storage::memory().await.unwrap();
    insert_lane(&pool, "plain", "plain", "lead", "/tmp", "")
        .await
        .unwrap();
    sqlx::query(
        "CREATE TRIGGER fail_history BEFORE INSERT ON lane_history
         BEGIN SELECT RAISE(ABORT, 'history'); END",
    )
    .execute(&pool)
    .await
    .unwrap();

    let moved = transition(&pool, "plain", LaneStatus::Working, Some("launched")).await;

    assert!(moved.is_err());
    let status: String = sqlx::query_scalar("SELECT status FROM lanes WHERE key = 'plain'")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(status, "queued");
}
