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
use ferryx_hub_engine::lanes::state::{insert_lane, transition, LaneStatus};
use ferryx_hub_engine::supervisor::changes::Change;
use ferryx_hub_engine::supervisor::{
    create_project, ensure_identity, AdmitRequest, BoundSession, ChannelProvider, ExecutionKind,
    ExecutionTarget, SupervisorRuntime,
};
use ferryx_hub_work::store::{self, Context, NewGoal};
use ferryx_hub_work::{
    testkit, Attempt, BlockKind, BlockRef, Command, Phase, RequestId, RunFailure, RunOutcome,
    SendResolution, Work,
};

#[path = "../../../ferryx-hub-core/tests/support/old_states.rs"]
mod old_states;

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
    sent: Arc<Sent>,
    oversight: Oversight,
}

impl Rig {
    async fn new(backend: Backend, state: AgentState) -> Self {
        Self::on(
            ferryx_hub_engine::storage::memory().await.unwrap(),
            backend,
            state,
        )
    }

    fn on(pool: SqlitePool, backend: Backend, state: AgentState) -> Self {
        let clock = Arc::new(FakeClock(AtomicI64::new(T0)));
        let sent = Arc::new(Sent::default());
        let oversight = Oversight::new(
            pool.clone(),
            SupervisorRuntime::of_test_thread(),
            clock.clone(),
            Arc::new(FixedStates(Mutex::new((backend, state)))),
            sent.clone(),
        );
        Self {
            pool,
            clock,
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

    async fn runnable(&self) -> usize {
        let mut conn = self.pool.acquire().await.unwrap();
        store::runnable(&mut conn, chrono::Utc::now().timestamp_millis())
            .await
            .unwrap()
            .len()
    }

    async fn obstacles(&self) -> Vec<String> {
        sqlx::query_scalar("SELECT body FROM lane_events WHERE kind = 'lane_obstacle' ORDER BY id")
            .fetch_all(&self.pool)
            .await
            .unwrap()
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

/// A goal whose instruction the dispatcher typed into a pane on `host`.
async fn typed_into_a_pane(rig: &Rig, host: &str) -> (String, String) {
    let (goal, lane) = rig.admit(Some((host, "typed-pane")), false).await;
    let claim = Command::Claim {
        run_id: "run-typed".into(),
        harness_id: String::new(),
        account_id: String::new(),
    };
    rig.command(&goal, claim).await;
    let dispatch = rig.work(&goal).await.attempt().cloned().unwrap();
    let started = Command::Started {
        attempt: ferryx_hub_work::Attempt {
            request: dispatch.request,
            generation: dispatch.generation,
            run_id: "run-typed".into(),
        },
        session: "typed-pane".into(),
    };
    rig.command(&goal, started).await;
    sqlx::query(
        "UPDATE supervisor_goal_runs SET fap_thread = 'typed-pane', pane_state = 'open'
          WHERE run_id = 'run-typed'",
    )
    .execute(&rig.pool)
    .await
    .unwrap();
    (goal, lane)
}

#[tokio::test]
async fn a_dispatchers_pane_worker_keeps_its_ceiling_and_is_asked_to_stop() {
    let rig = Rig::new(Backend::MhcPane, AgentState::Working).await;
    let (goal, _) = typed_into_a_pane(&rig, "local").await;

    rig.minutes(0, DEFAULT_WALL_MINUTES + 1).await;

    assert!(rig.work(&goal).await.has_block(BlockKind::CeilingPause));
    let asked = rig
        .count("SELECT COUNT(*) FROM supervisor_goal_runs WHERE stop_asked_at IS NOT NULL")
        .await;
    assert_eq!(asked, 1);
}

#[tokio::test]
async fn a_dispatchers_pane_that_died_ends_its_run() {
    let rig = Rig::new(Backend::MhcPane, AgentState::Idle).await;
    let (goal, _) = typed_into_a_pane(&rig, "local").await;

    let report = reconcile_open_lanes(
        &rig.pool,
        &SupervisorRuntime::of_test_thread(),
        &Probe::new(false),
        None,
    )
    .await
    .unwrap();

    assert_eq!(report.lost, 1);
    assert!(rig.work(&goal).await.run.is_none());
}

#[tokio::test]
async fn a_paired_run_is_left_for_its_hosts_recorded_result() {
    let rig = Rig::new(Backend::MhcPane, AgentState::Idle).await;
    let (goal, _) = typed_into_a_pane(&rig, "box").await;

    // The host may hold the run's result: the dispatcher's watch reads it, or reports the run
    // unobserved. A session that is gone says neither.
    let report = reconcile_open_lanes(
        &rig.pool,
        &SupervisorRuntime::of_test_thread(),
        &Probe::new(false),
        None,
    )
    .await
    .unwrap();

    assert_eq!(report.lost, 0);
    assert_eq!(rig.work(&goal).await.phase, Phase::Running);
}

#[tokio::test]
async fn pausing_a_handed_over_goal_sends_nothing_to_its_pane() {
    let rig = Rig::new(Backend::MhcPane, AgentState::Idle).await;
    let (goal, lane) = rig.admit(Some(("local", "owners-pane")), true).await;

    assert!(rig.pause(&lane).await);
    rig.minutes(0, 300).await;
    let probe = Probe::new(true);
    reconcile_open_lanes(
        &rig.pool,
        &SupervisorRuntime::of_test_thread(),
        &probe,
        None,
    )
    .await
    .unwrap();

    assert_eq!(rig.sent().len(), 0, "{:?}", rig.sent());
    assert_eq!(rig.lane_status(&lane).await, "blocked");
    assert!(rig.work(&goal).await.has_block(BlockKind::OwnerPause));

    // The store asks no worker of an observed goal to stop; it does ask a goal's own worker.
    let observed = Rig::new(Backend::MhcPane, AgentState::Idle).await;
    let (handed, _) = observed.admit(Some(("local", "owners-pane")), true).await;
    let own = Rig::new(Backend::MhcPane, AgentState::Idle).await;
    let (running, _) = own.running().await;
    for (rig, goal, stops) in [(&observed, handed, 0), (&own, running, 1)] {
        let revision = rig.work(&goal).await.revision;
        let revocations = Revocations::default();
        let applied = store::apply(
            &rig.pool,
            &context(&revocations),
            &goal,
            Command::Pause { revision },
        )
        .await
        .unwrap();
        assert_eq!(applied.stop_workers.len(), stops, "{goal}");
    }
}

#[tokio::test]
async fn a_handed_over_session_at_its_ceiling_is_held_and_not_stopped() {
    let rig = Rig::new(Backend::MhcPane, AgentState::Idle).await;
    let (goal, lane) = rig.admit(Some(("local", "owners-pane")), true).await;

    rig.minutes(0, DEFAULT_WALL_MINUTES).await;

    assert!(rig.work(&goal).await.has_block(BlockKind::CeilingPause));
    assert!(pause::is_paused(&rig.pool, &lane).await.unwrap());
    // Idle for hours: no reminder is typed into the owner's pane, and the lead hears of the stall.
    assert_eq!(rig.sent().len(), 0, "{:?}", rig.sent());
    assert_eq!(
        rig.count("SELECT COUNT(*) FROM lane_events WHERE kind = 'lane_stall'")
            .await,
        1
    );
    let notices = rig.obstacles().await;
    assert_eq!(notices.len(), 1);
    assert!(!notices[0].contains("stopped at"), "{notices:?}");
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
    // A goal's worker is stopped by what the store recorded, never by the pane read for the lane.
    assert_eq!(rig.sent().len(), 0, "{:?}", rig.sent());
    assert_eq!(
        rig.count("SELECT COUNT(*) FROM lane_events WHERE kind = 'lane_obstacle'")
            .await,
        1
    );
    assert_eq!(rig.count("SELECT COUNT(*) FROM work_outbox").await, 1);
    assert_eq!(rig.count("SELECT COUNT(*) FROM lane_pauses").await, 0);

    assert!(
        pause::resume(&rig.pool, &SupervisorRuntime::of_test_thread(), &lane)
            .await
            .unwrap()
    );
    let released = rig.work(&goal).await;
    assert_eq!(
        (released.phase, released.run_state()),
        (Phase::Running, "running")
    );
    assert_eq!(rig.lane_status(&lane).await, "working");
}

/// A pause, a lost host and a wait for capacity: none of that time is spent.
#[tokio::test]
async fn open_blocks_hold_a_runs_clocks() {
    let goal_rig = Rig::new(Backend::Claude, AgentState::Idle).await;
    let (goal, lane) = goal_rig.running().await;
    let block = |kind, open| {
        if open {
            Command::OpenBlock {
                detail: None,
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
    // Pause, minutes 10 to 30.
    assert!(goal_rig.pause(&lane).await);
    goal_rig.minutes(10, 29).await;
    assert!(
        pause::resume(&goal_rig.pool, &SupervisorRuntime::of_test_thread(), &lane)
            .await
            .unwrap()
    );
    goal_rig.minutes(30, 49).await;
    // Host lost, minutes 50 to 70.
    goal_rig
        .command(&goal, block(BlockKind::HostUnreachable, true))
        .await;
    goal_rig.minutes(50, 69).await;
    goal_rig
        .command(&goal, block(BlockKind::HostUnreachable, false))
        .await;
    goal_rig.minutes(70, 89).await;
    // No capacity, minutes 90 to 120.
    goal_rig
        .command(&goal, block(BlockKind::Capacity, true))
        .await;
    goal_rig.minutes(90, 119).await;
    goal_rig
        .command(&goal, block(BlockKind::Capacity, false))
        .await;
    goal_rig.minutes(120, 130).await;

    // 130 minutes, 20 + 20 + 30 of them held.
    assert_eq!(goal_rig.used_minutes(&lane, 130).await, 60);
}

#[tokio::test]
async fn a_pane_that_dies_under_the_owners_pause_ends_its_run_and_starts_nothing() {
    let rig = Rig::new(Backend::Claude, AgentState::Idle).await;
    let (goal, lane) = rig.running().await;
    assert!(rig.pause(&lane).await);

    let report = reconcile_open_lanes(
        &rig.pool,
        &SupervisorRuntime::of_test_thread(),
        &Probe::new(false),
        None,
    )
    .await
    .unwrap();

    assert_eq!(report.lost, 1);
    // Nobody can call the lost run failed: its end is recorded and the owner says what arrived.
    let ended = rig.work(&goal).await;
    assert!(ended.run.is_none());
    assert!(ended.has_block(BlockKind::OwnerPause));
    assert!(ended.has_block(BlockKind::UnknownSend));
    assert_eq!(rig.lane_status(&lane).await, "blocked");
    // A second pass finds the end recorded and reports nothing again.
    let again = reconcile_open_lanes(
        &rig.pool,
        &SupervisorRuntime::of_test_thread(),
        &Probe::new(false),
        None,
    )
    .await
    .unwrap();
    assert_eq!(again.lost, 0);
    // With the send answered the goal is queued, and only the pause still keeps it from starting.
    let revision = rig.work(&goal).await.revision;
    rig.command(
        &goal,
        Command::ResolveSend {
            revision,
            resolution: SendResolution::Resend,
        },
    )
    .await;
    assert_eq!(rig.work(&goal).await.phase, Phase::Queued);
    assert_eq!(rig.runnable().await, 0);
    assert!(
        pause::resume(&rig.pool, &SupervisorRuntime::of_test_thread(), &lane)
            .await
            .unwrap()
    );
    assert_eq!(rig.runnable().await, 1);
}

#[tokio::test]
async fn a_handed_over_session_that_ended_on_a_paired_host_is_reported_to_its_goal() {
    let rig = Rig::new(Backend::Claude, AgentState::Idle).await;
    let (goal, lane) = rig.admit(Some(("box", "owners-pane")), true).await;
    let probe = Probe::new(false);

    reconcile_open_lanes(
        &rig.pool,
        &SupervisorRuntime::of_test_thread(),
        &probe,
        None,
    )
    .await
    .unwrap();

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
    reconcile_open_lanes(
        &rig.pool,
        &SupervisorRuntime::of_test_thread(),
        &Probe::new(false),
        None,
    )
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

#[tokio::test]
async fn pause_and_continue_in_a_chat_thread_work_in_every_open_phase() {
    use ferryx_hub_engine::chat::owner_turn::hub_command;
    let question = (
        BlockKind::WorkerQuestion,
        Some(BlockRef::Request(RequestId {
            revision: 1,
            ordinal: 0,
        })),
    );
    for (phase, blocks) in [
        (Phase::Queued, vec![]),
        (Phase::Sending, vec![]),
        (Phase::Running, vec![]),
        (Phase::Running, vec![question]),
        (Phase::Checking, vec![]),
    ] {
        let rig = Rig::new(Backend::Claude, AgentState::Idle).await;
        let (goal, lane) = rig.admit(None, false).await;
        testkit::put(&rig.pool, &goal, phase, &blocks)
            .await
            .unwrap();
        sqlx::query("UPDATE lanes SET thread_channel_id = ? WHERE key = ?")
            .bind(ferryx_hub_engine::lanes::threads::thread_ref("C1", "50.1"))
            .bind(&lane)
            .execute(&rig.pool)
            .await
            .unwrap();
        let say = |text| hub_command(&rig.pool, Some(("C1", "50.1")), Some("owner"), text);

        let held = say("pause").await;
        assert!(
            rig.work(&goal).await.has_block(BlockKind::OwnerPause),
            "{phase:?} {blocks:?}: {held:?}"
        );
        let continued = say("continue").await;
        assert!(
            !rig.work(&goal).await.has_pause(),
            "{phase:?} {blocks:?}: {continued:?}"
        );
    }
}

#[tokio::test]
async fn a_database_held_at_its_ceiling_passes_its_check_after_the_upgrade() {
    use ferryx_hub_engine::supervisor::completion::RunEvidence;
    use ferryx_hub_engine::supervisor::settlement::{
        record_claim, ClaimRecord, Claimed, PassedCheck,
    };
    use ferryx_hub_engine::supervisor::{goal_of, hold::session_held, panel_contract::SessionRef};

    let dir = ferryx_hub_core::test_dirs::ShortDir::new("ceiling-upgrade");
    let pool = testkit::old_database(&dir.join("hub.db")).await.unwrap();
    let mut case = old_states::named()
        .into_iter()
        .find(|case| case.name == "verifying")
        .unwrap();
    case.lane_paused = Some("oversight:ceiling");
    old_states::fill(&pool, &[case]).await;
    ferryx_hub_core::storage::migrator()
        .run(&pool)
        .await
        .unwrap();
    let (goal, lane) = (old_states::goal_id(0), old_states::lane_key(0));
    let rig = Rig::on(pool, Backend::Claude, AgentState::Idle);
    assert_eq!(
        rig.count("SELECT COUNT(*) FROM lane_pauses WHERE resumed_at IS NULL")
            .await,
        0
    );

    rig.minutes(0, 0).await;

    let work = rig.work(&goal).await;
    assert!(!work.has_pause(), "{:?}", work.blocks);
    assert!(!session_held(&rig.pool, &SessionRef::new("h", "ses"))
        .await
        .unwrap());
    // A row some later path leaves behind says nothing about a goal's lane either.
    sqlx::query("UPDATE lane_pauses SET resumed_at = NULL WHERE lane_key = ?")
        .bind(&lane)
        .execute(&rig.pool)
        .await
        .unwrap();
    assert!(!session_held(&rig.pool, &SessionRef::new("h", "ses"))
        .await
        .unwrap());
    let supervised = goal_of(&rig.pool, &goal).await.unwrap().unwrap();
    let contract_revision: i64 =
        sqlx::query_scalar("SELECT revision FROM lane_goal WHERE lane_key = ?")
            .bind(&lane)
            .fetch_one(&rig.pool)
            .await
            .unwrap();
    let record = ClaimRecord {
        goal_id: goal.clone(),
        goal_revision: supervised.revision,
        contract_revision,
        generation: 1,
        run: RunEvidence {
            project_id: supervised.project_id.clone(),
            goal_id: goal.clone(),
            goal_revision: supervised.revision,
            host_id: "h".to_owned(),
            run_id: "run".to_owned(),
            request_id: "request".to_owned(),
            provider_session_id: None,
            source_revision: None,
            evidence_refs: Vec::new(),
        },
        verdicts: Vec::new(),
    };
    let passed = PassedCheck {
        request_revision: work.request_revision,
        evidence: "report",
        cwd: "/",
        stopper: None,
    };
    let claimed = record_claim(
        &rig.pool,
        &SupervisorRuntime::of_test_thread(),
        &supervised,
        &record,
        passed,
    )
    .await
    .unwrap();
    assert!(matches!(claimed, Claimed::Open { .. }), "{claimed:?}");
}

#[tokio::test]
async fn a_ceiling_hold_that_failed_is_tried_again_and_told_once() {
    let rig = Rig::new(Backend::MhcPane, AgentState::Working).await;
    let (goal, _) = rig.running().await;
    sqlx::query(
        "CREATE TRIGGER fail_hold BEFORE INSERT ON work_blocks WHEN NEW.kind = 'ceiling_pause'
         BEGIN SELECT RAISE(ABORT, 'hold'); END",
    )
    .execute(&rig.pool)
    .await
    .unwrap();

    rig.minutes(0, DEFAULT_WALL_MINUTES + 3).await;

    assert!(!rig.work(&goal).await.has_pause());
    assert_eq!(rig.obstacles().await.len(), 1);
    sqlx::query("DROP TRIGGER fail_hold")
        .execute(&rig.pool)
        .await
        .unwrap();
    rig.minutes(DEFAULT_WALL_MINUTES + 4, DEFAULT_WALL_MINUTES + 4)
        .await;
    assert!(rig.work(&goal).await.has_block(BlockKind::CeilingPause));
}

#[tokio::test]
async fn a_second_ceiling_after_a_resume_holds_again_and_its_stopped_run_waits() {
    let rig = Rig::new(Backend::MhcPane, AgentState::Working).await;
    let (goal, lane) = rig.running().await;
    rig.minutes(0, DEFAULT_WALL_MINUTES).await;
    assert!(
        pause::resume(&rig.pool, &SupervisorRuntime::of_test_thread(), &lane)
            .await
            .unwrap()
    );

    // The continued run has its whole time again.
    rig.minutes(DEFAULT_WALL_MINUTES + 1, 2 * DEFAULT_WALL_MINUTES)
        .await;
    assert!(!rig.work(&goal).await.has_pause());
    rig.minutes(2 * DEFAULT_WALL_MINUTES + 1, 2 * DEFAULT_WALL_MINUTES + 1)
        .await;

    let held = rig.work(&goal).await;
    assert!(held.has_block(BlockKind::CeilingPause));
    assert_eq!(rig.obstacles().await.len(), 2);
    // The stop ends the run: the goal is queued and starts only after the release.
    let dispatch = held.attempt().unwrap();
    let run = held.run.as_ref().unwrap();
    rig.command(
        &goal,
        Command::RunEnded {
            attempt: Attempt {
                request: dispatch.request,
                generation: dispatch.generation,
                run_id: run.run_id.clone(),
            },
            outcome: RunOutcome::Interrupted {
                failure: RunFailure {
                    code: "STOPPED".to_owned(),
                    text: "stopped at the ceiling".to_owned(),
                },
            },
            usage: None,
        },
    )
    .await;
    assert_eq!(rig.work(&goal).await.phase, Phase::Queued);
    assert_eq!(rig.runnable().await, 0);
    assert!(
        pause::resume(&rig.pool, &SupervisorRuntime::of_test_thread(), &lane)
            .await
            .unwrap()
    );
    assert_eq!(rig.runnable().await, 1);
}

#[tokio::test]
async fn continuing_past_a_spent_token_ceiling_keeps_the_time_ceiling() {
    let rig = Rig::new(Backend::Claude, AgentState::Working).await;
    let (goal, lane) = rig.running().await;
    let ceilings = Ceilings {
        tokens: Some(10),
        ..Ceilings::default()
    };
    start_run(&rig.pool, &lane, ceilings, T0).await.unwrap();
    record_usage(&rig.pool, &lane, Some(20), None, T0)
        .await
        .unwrap();
    rig.minutes(0, 0).await;
    assert!(rig.work(&goal).await.has_block(BlockKind::CeilingPause));
    assert!(
        pause::resume(&rig.pool, &SupervisorRuntime::of_test_thread(), &lane)
            .await
            .unwrap()
    );

    rig.minutes(1, 60).await;
    assert!(!rig.work(&goal).await.has_pause());
    rig.minutes(61, DEFAULT_WALL_MINUTES + 1).await;

    assert!(rig.work(&goal).await.has_block(BlockKind::CeilingPause));
}

/// Continuing past a spent limit grants its original amount once more from the use so far; a limit
/// the run has not reached keeps its value.
async fn a_spent_limit_is_granted_once_more(spend_tokens: i64, spend_cost: i64) {
    let rig = Rig::new(Backend::Claude, AgentState::Working).await;
    let (goal, lane) = rig.running().await;
    let spent_limit = |tokens: bool| if tokens { 10 } else { 1000 };
    let tokens_spent = spend_tokens > 0;
    let ceilings = Ceilings {
        tokens: Some(spent_limit(tokens_spent)),
        cost_micros: Some(spent_limit(!tokens_spent)),
        ..Ceilings::default()
    };
    start_run(&rig.pool, &lane, ceilings, T0).await.unwrap();
    // One unit is 1 token or 1 micro-USD of the limit that gets spent, whose allowance is 10.
    let spend = |units: i64| {
        record_usage(
            &rig.pool,
            &lane,
            Some(units * spend_tokens),
            Some(units * spend_cost),
            T0,
        )
    };
    let limits = |minute: i64| {
        let (pool, lane) = (rig.pool.clone(), lane.clone());
        async move {
            let shown = status(&pool, &lane, T0 + minute * MINUTE_MS)
                .await
                .unwrap()
                .unwrap();
            let limit = |view| match view {
                CeilingView::Known { limit, .. } => limit,
                other => panic!("no limit: {other:?}"),
            };
            if tokens_spent {
                (limit(shown.tokens), limit(shown.cost_micros))
            } else {
                (limit(shown.cost_micros), limit(shown.tokens))
            }
        }
    };

    spend(20).await.unwrap();
    rig.minutes(0, 0).await;
    assert!(rig.work(&goal).await.has_block(BlockKind::CeilingPause));
    assert!(
        pause::resume(&rig.pool, &SupervisorRuntime::of_test_thread(), &lane)
            .await
            .unwrap()
    );
    rig.minutes(1, 1).await;
    assert_eq!(limits(1).await, (30, 1000));

    // A resume of the owner's own pause grants nothing.
    assert!(rig.pause(&lane).await);
    assert!(
        pause::resume(&rig.pool, &SupervisorRuntime::of_test_thread(), &lane)
            .await
            .unwrap()
    );
    rig.minutes(2, 2).await;
    assert_eq!(limits(2).await, (30, 1000));

    spend(9).await.unwrap();
    rig.minutes(3, 3).await;
    assert!(!rig.work(&goal).await.has_pause());
    spend(3).await.unwrap();
    rig.minutes(4, 4).await;
    assert!(rig.work(&goal).await.has_block(BlockKind::CeilingPause));

    // The second resume gives the use so far plus the original allowance, not a doubled one.
    assert!(
        pause::resume(&rig.pool, &SupervisorRuntime::of_test_thread(), &lane)
            .await
            .unwrap()
    );
    rig.minutes(5, 5).await;
    assert_eq!(limits(5).await, (42, 1000));
    spend(10).await.unwrap();
    rig.minutes(6, 6).await;
    assert!(rig.work(&goal).await.has_block(BlockKind::CeilingPause));
}

#[tokio::test]
async fn a_spent_token_ceiling_is_granted_once_more_and_holds_again() {
    a_spent_limit_is_granted_once_more(1, 0).await;
}

#[tokio::test]
async fn a_spent_cost_ceiling_is_granted_once_more_and_holds_again() {
    a_spent_limit_is_granted_once_more(0, 1).await;
}

#[tokio::test]
async fn one_goal_that_refuses_its_release_does_not_stop_the_pass_for_the_others() {
    let rig = Rig::new(Backend::Claude, AgentState::Idle).await;
    let mut goals = Vec::new();
    for name in ["broken", "fine"] {
        let goal = testkit::admit(&rig.pool, name).await.unwrap().goal_id;
        testkit::put(
            &rig.pool,
            &goal,
            Phase::Checking,
            &[(BlockKind::CeilingPause, None)],
        )
        .await
        .unwrap();
        goals.push(goal);
    }
    sqlx::query(&format!(
        "CREATE TRIGGER fail_release BEFORE UPDATE ON work_blocks WHEN OLD.goal_id = '{}'
         BEGIN SELECT RAISE(ABORT, 'release'); END",
        goals[0]
    ))
    .execute(&rig.pool)
    .await
    .unwrap();

    rig.minutes(0, 0).await;

    assert!(rig.work(&goals[0]).await.has_pause());
    assert!(!rig.work(&goals[1]).await.has_pause());
}

/// The notice relay and the watchdog sleep until a goal is announced.
#[tokio::test]
async fn a_lane_pause_and_resume_announce_their_goal() {
    let rig = Rig::new(Backend::Claude, AgentState::Idle).await;
    let (goal, lane) = rig.running().await;
    let runtime = SupervisorRuntime::of_test_thread();
    let mut changes = runtime.changes().subscribe();

    assert!(rig.pause(&lane).await);
    assert_eq!(changes.try_recv(), Ok(Change::Goal(goal.clone())));

    assert!(pause::resume(&rig.pool, &runtime, &lane).await.unwrap());
    assert_eq!(changes.try_recv(), Ok(Change::Goal(goal)));
}
