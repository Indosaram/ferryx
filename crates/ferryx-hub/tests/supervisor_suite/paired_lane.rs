//! Supervisor lanes on a paired host (track T7): a lane pane launched on that host with the same
//! guarantees as a local one, each decided from the host's own facts; a typed refusal when the
//! host cannot; and an unreachable host that holds the goal until it returns, never re-sending
//! what may already have run.
use crate::work::transition_goal;
use std::sync::Arc;

use sqlx::SqlitePool;

use ferryx_hub::agent_control::{pty_run_id, AgentOp, RecordingControl, LOCAL_HOST_ID};
use ferryx_hub::goals::contract::RequirementSpec;
use ferryx_hub::goals::types::SendOutcome;
use ferryx_hub::paired_lane::{
    fake::FakeHost, scoped, HostRefusal, PairedLaneHost, PAIRED_HOST_UNREACHABLE,
};
use ferryx_hub::supervisor::admission::{
    submit_work, ActorContext, OperationClass, OwnerChoices, SubmitOutcome, SubmitWork,
};
use ferryx_hub::supervisor::dispatcher::{DispatchResult, Dispatcher, REMOTE_LAUNCH_UNAVAILABLE};
use ferryx_hub::supervisor::lane_admission::{AdmissionLimits, HostReadings, LANE_RESOURCES_LOW};
use ferryx_hub::supervisor::*;

const OWNER: &str = "qa-owner";
const PAIRED: &str = "paired-host-1";
const CHECKOUT: &str = "/work/qa";

async fn owner_pool() -> SqlitePool {
    let pool = ferryx_hub::storage::memory().await.unwrap();
    provision_owner(
        &pool,
        OWNER,
        "qa-supervisor",
        "qa:qa-supervisor",
        PAIRED,
        "/work/qa/.git",
    )
    .await
    .unwrap();
    pool
}

async fn admit(pool: &SqlitePool, message_id: &str) -> (String, String, String) {
    admit_with(pool, message_id, OwnerChoices::default()).await
}

async fn admit_with(
    pool: &SqlitePool,
    message_id: &str,
    choices: OwnerChoices,
) -> (String, String, String) {
    let actor = ActorContext {
        principal: OWNER.into(),
        source_adapter: ChannelProvider::CLI,
        source_message_id: message_id.into(),
        source_body: "Create result.txt containing READY.".into(),
        original_body: None,
        channel_binding_id: None,
        choices,
    };
    let work = SubmitWork {
        project_id: None,
        host_id: None,
        kind: None,
        title: "Write result.txt".into(),
        instruction: "Create result.txt containing READY.".into(),
        requirements: vec![RequirementSpec {
            id: "r1".into(),
            text: "result.txt contains READY".into(),
            verifier: "verify.sh exits 0".into(),
        }],
        cwd: None,
        operations: OperationClass::BASELINE.to_vec(),
        turn_limit: None,
    };
    match submit_work(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        &actor,
        &work,
    )
    .await
    .unwrap()
    {
        SubmitOutcome::Admitted(work) => (
            work.receipt.goal_id,
            work.receipt.dispatch_request_id,
            work.receipt.lane_key,
        ),
        other => panic!("expected an admitted goal, got {other:?}"),
    }
}

/// Room on the host for a lane under the default bounds.
fn roomy() -> HostReadings {
    HostReadings {
        disk_free_bytes: Some(500_000_000_000),
        memory_total_bytes: Some(64_000_000_000),
        memory_available_bytes: Some(32_000_000_000),
    }
}

fn host() -> Arc<FakeHost> {
    let host = Arc::new(FakeHost::default());
    *host.readings.lock().unwrap() = roomy();
    host
}

/// The dispatcher of a hub on another machine: `PAIRED` is a paired host to it, and its own
/// launcher must never be used for that host.
fn dispatcher(pool: &SqlitePool, control: Arc<RecordingControl>) -> Dispatcher {
    Dispatcher::new(
        pool.clone(),
        ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        control,
        ferryx_hub::supervisor::run_queue::RunQueue::new(
            pool.clone(),
            ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        ),
        LOCAL_HOST_ID,
    )
    .with_admission_limits(AdmissionLimits::default())
}

fn sends(control: &RecordingControl) -> Vec<(Option<String>, String, String)> {
    control
        .ops()
        .into_iter()
        .filter_map(|(host, op)| match op {
            AgentOp::Send {
                session_id,
                request_id,
                ..
            } => Some((host, session_id, request_id)),
            _ => None,
        })
        .collect()
}

async fn lane_row(pool: &SqlitePool, lane: &str) -> (String, Option<String>) {
    sqlx::query_as("SELECT cwd, host_id FROM lanes WHERE key = ?")
        .bind(lane)
        .fetch_one(pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn a_paired_host_lane_is_launched_on_that_host_from_its_own_facts() {
    let pool = owner_pool().await;
    let (goal_id, request_id, lane) = admit(&pool, "m-1").await;
    assert_eq!(lane_row(&pool, &lane).await.0, CHECKOUT);
    let control = Arc::new(RecordingControl::observing());
    let host = host();
    let drained = scoped(host.clone(), dispatcher(&pool, control.clone()).drain()).await;
    assert_eq!(
        drained,
        vec![DispatchResult::Transmitted {
            request_id: request_id.clone(),
            outcome: SendOutcome::Started
        }]
    );
    // Admission read the host's resources, the host created the worktree from its checkout,
    // and the agent was launched there.
    let tree = format!("{CHECKOUT}/.ferryx-worktrees/ws/lane-{lane}");
    assert_eq!(
        host.calls(),
        vec![
            format!("readings {PAIRED} {CHECKOUT}"),
            format!("worktree {PAIRED} {CHECKOUT} {lane}"),
            format!("launch {PAIRED} {tree}"),
        ]
    );
    // The lane points at the host's worktree, recorded as the hub's own for that host.
    assert_eq!(
        lane_row(&pool, &lane).await,
        (tree.clone(), Some(PAIRED.to_owned()))
    );
    let recorded: (String, Option<String>, Option<String>) = sqlx::query_as(
        "SELECT repo, host_id, start_commit FROM lane_owned_worktrees WHERE lane_key = ? AND path = ?",
    )
    .bind(&lane)
    .bind(&tree)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        recorded,
        (
            CHECKOUT.to_owned(),
            Some(PAIRED.to_owned()),
            Some("abc123".to_owned())
        )
    );
    // The launch context: that hub-created worktree of a project the owner registered on that
    // host, so its trust dialog may be accepted there and nowhere else.
    let launched = host.lanes.lock().unwrap()[0].clone();
    let owned = launched.owned_worktree.clone().unwrap();
    assert_eq!(
        (owned.path.as_str(), owned.host_id.as_deref()),
        (tree.as_str(), Some(PAIRED))
    );
    assert!(launched.registered_project);
    assert!(ferryx_hub::supervisor::lane_launch::auto_trust(&launched, &tree, false).is_ok());
    // The brief went to the launched pane on that host, once.
    assert_eq!(
        sends(&control),
        vec![(
            Some(PAIRED.to_owned()),
            "remote-pane".to_owned(),
            request_id
        )]
    );
    let binding = execution_binding_of(&pool, &goal_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(binding.provider_session_id.as_deref(), Some("remote-pane"));
}

#[tokio::test]
async fn a_paired_host_that_cannot_launch_holds_the_goal_with_its_reason() {
    // Short of disk on the host: the goal stays queued naming the host, nothing created.
    let pool = owner_pool().await;
    let (goal_id, _, _) = admit(&pool, "m-1").await;
    let control = Arc::new(RecordingControl::observing());
    let host = host();
    host.readings.lock().unwrap().disk_free_bytes = Some(1);
    let drained = scoped(host.clone(), dispatcher(&pool, control.clone()).drain()).await;
    assert!(
        matches!(drained.as_slice(), [DispatchResult::Skipped { code, .. }] if code == LANE_RESOURCES_LOW),
        "queued for the host's resources: {drained:?}"
    );
    let goal = goal_of(&pool, &goal_id).await.unwrap().unwrap();
    assert_eq!(goal.run_state, RunState::Ready);
    assert!(goal.state_detail.unwrap_or_default().contains(PAIRED));
    assert_eq!(
        host.calls().len(),
        1,
        "only the readings were asked: {:?}",
        host.calls()
    );

    // A host whose agent launch is refused (an older host): typed, with the host's code.
    let pool = owner_pool().await;
    let (goal_id2, _, _) = admit(&pool, "m-2").await;
    let host = self::host();
    *host.launch_refusal.lock().unwrap() = Some(HostRefusal::new(
        "PAIRED_HOST_CAPABILITY_UNAVAILABLE",
        "agentControlSpawnV1 missing",
    ));
    let drained = scoped(host, dispatcher(&pool, control.clone()).drain()).await;
    match drained.as_slice() {
        [DispatchResult::Held {
            state: RunState::Degraded,
            detail,
            ..
        }] if detail.starts_with(REMOTE_LAUNCH_UNAVAILABLE)
            && detail.contains("PAIRED_HOST_CAPABILITY_UNAVAILABLE") => {}
        other => panic!("held REMOTE_LAUNCH_UNAVAILABLE: {other:?}"),
    }
    // No paired-host transport at all: the same typed refusal.
    let pool = owner_pool().await;
    let (goal_id3, _, _) = admit(&pool, "m-3").await;
    match dispatcher(&pool, control.clone()).drain().await.as_slice() {
        [DispatchResult::Held { detail, .. }] if detail.starts_with(REMOTE_LAUNCH_UNAVAILABLE) => {}
        other => panic!("held REMOTE_LAUNCH_UNAVAILABLE without a transport: {other:?}"),
    }
    assert!(sends(&control).is_empty(), "nothing was sent anywhere");
    let _ = (goal_id, goal_id2, goal_id3);
}

#[tokio::test]
async fn an_unreachable_host_holds_the_dispatch_unsent_until_it_returns() {
    let pool = owner_pool().await;
    let (goal_id, request_id, _) = admit(&pool, "m-1").await;
    let control = Arc::new(RecordingControl::observing());
    let host = host();
    host.set_offline(PAIRED, Some("relay session closed"));
    let dispatcher = dispatcher(&pool, control.clone());
    let drained = scoped(host.clone(), dispatcher.drain()).await;
    assert_eq!(
        drained,
        vec![DispatchResult::Skipped {
            request_id: request_id.clone(),
            code: PAIRED_HOST_UNREACHABLE.into()
        }]
    );
    let goal = goal_of(&pool, &goal_id).await.unwrap().unwrap();
    // Held by a block with a limit, shown degraded.
    assert_eq!(goal.run_state, RunState::Degraded, "nothing was claimed");
    assert!(goal
        .state_detail
        .as_deref()
        .unwrap()
        .starts_with(PAIRED_HOST_UNREACHABLE));
    assert!(
        host.calls().is_empty() && control.ops().is_empty(),
        "the host was not asked anything"
    );

    // Back online: the same intent goes out, once.
    host.set_offline(PAIRED, None);
    let drained = scoped(host.clone(), dispatcher.drain()).await;
    assert_eq!(
        drained,
        vec![DispatchResult::Transmitted {
            request_id: request_id.clone(),
            outcome: SendOutcome::Started
        }]
    );
    assert_eq!(sends(&control).len(), 1);
}

#[tokio::test]
async fn a_launch_cut_off_by_the_host_is_requeued_when_the_host_returns() {
    let pool = owner_pool().await;
    let (goal_id, request_id, _) = admit(&pool, "m-1").await;
    let control = Arc::new(RecordingControl::observing());
    let host = host();
    // The host drops between the reachability check and the launch.
    *host.launch_refusal.lock().unwrap() = Some(HostRefusal::new(
        PAIRED_HOST_UNREACHABLE,
        "relay session closed",
    ));
    let dispatcher = dispatcher(&pool, control.clone());
    match scoped(host.clone(), dispatcher.drain()).await.as_slice() {
        [DispatchResult::Held {
            state: RunState::Degraded,
            detail,
            ..
        }] if detail.starts_with(PAIRED_HOST_UNREACHABLE) => {}
        other => panic!("held PAIRED_HOST_UNREACHABLE: {other:?}"),
    }
    // Still offline: nothing resumes.
    host.set_offline(PAIRED, Some("relay session closed"));
    assert_eq!(
        scoped(host.clone(), dispatcher.resume_paired_hosts()).await,
        0
    );
    assert_eq!(
        goal_of(&pool, &goal_id).await.unwrap().unwrap().run_state,
        RunState::Degraded
    );
    // Back: the never-sent goal is requeued with a new intent and launched on the kept worktree.
    host.set_offline(PAIRED, None);
    *host.launch_refusal.lock().unwrap() = None;
    assert_eq!(
        scoped(host.clone(), dispatcher.resume_paired_hosts()).await,
        1
    );
    assert_eq!(
        goal_of(&pool, &goal_id).await.unwrap().unwrap().run_state,
        RunState::Ready
    );
    let drained = scoped(host.clone(), dispatcher.drain()).await;
    assert!(
        matches!(drained.as_slice(), [DispatchResult::Transmitted { request_id: next, outcome: SendOutcome::Started }] if *next != request_id),
        "{drained:?}"
    );
    let worktrees = host
        .calls()
        .iter()
        .filter(|call| call.starts_with("worktree "))
        .count();
    assert_eq!(
        worktrees,
        1,
        "the host's worktree is reused: {:?}",
        host.calls()
    );
    assert_eq!(sends(&control).len(), 1);
}

#[tokio::test]
async fn a_started_run_whose_host_went_offline_is_watched_again_never_resent() {
    let pool = owner_pool().await;
    // A run that started on the paired host's pane.
    let pane = OwnerChoices {
        host_id: Some(PAIRED.into()),
        session_id: Some("remote-pane".into()),
        ..OwnerChoices::default()
    };
    let (goal_id, _, _) = admit_with(&pool, "m-1", pane).await;
    let run_id = pty_run_id("remote-pane", RecordingControl::EPOCH, 1);
    crate::work::start(&pool, &goal_id, "run-paired", "remote-pane").await;
    sqlx::query("UPDATE supervisor_goal_runs SET target_run = ? WHERE run_id = 'run-paired'")
        .bind(&run_id)
        .execute(&pool)
        .await
        .unwrap();
    let hold = ferryx_hub_work::Command::OpenBlock {
        kind: ferryx_hub_work::BlockKind::HostUnreachable,
        reference: None,
        detail: Some(format!(
            "{PAIRED_HOST_UNREACHABLE}: its end was not observed"
        )),
    };
    crate::work::command(&pool, &goal_id, hold).await;

    // The host's waits never answer here, so the watch armed again stays on the run.
    let control = Arc::new(RecordingControl::observing());
    control
        .hang
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let dispatcher = dispatcher(&pool, control.clone());
    let host = host();
    host.set_offline(PAIRED, Some("relay session closed"));
    assert_eq!(
        scoped(host.clone(), dispatcher.resume_paired_hosts()).await,
        0
    );
    host.set_offline(PAIRED, None);
    assert_eq!(scoped(host, dispatcher.resume_paired_hosts()).await, 1);
    // Running again on the same run; nothing re-sent and no new intent.
    assert_eq!(
        goal_of(&pool, &goal_id).await.unwrap().unwrap().run_state,
        RunState::Running
    );
    assert!(sends(&control).is_empty());
    assert_eq!(dispatches_of(&pool, &goal_id).await.unwrap().len(), 1);
}

/// What the paired host does to the hub from inside its agent launch: after the claim, before
/// the transmit.
enum DuringLaunch {
    /// The owner pauses the goal.
    Pause(String),
    /// A table the post-claim grant check reads breaks.
    BreakStore,
}

/// [`FakeHost`] that acts on the hub while it launches the agent.
struct ActingHost {
    inner: Arc<FakeHost>,
    pool: SqlitePool,
    act: DuringLaunch,
}

#[async_trait::async_trait]
impl PairedLaneHost for ActingHost {
    async fn reach(&self, host_id: &str) -> ferryx_hub::paired_lane::HostReach {
        self.inner.reach(host_id).await
    }

    async fn resolve_host(&self, name: &str) -> Result<Option<String>, HostRefusal> {
        self.inner.resolve_host(name).await
    }

    async fn readings(&self, host_id: &str, cwd: &str) -> Result<HostReadings, HostRefusal> {
        self.inner.readings(host_id, cwd).await
    }

    async fn create_worktree(
        &self,
        host_id: &str,
        checkout: &str,
        lane_key: &str,
    ) -> Result<ferryx_hub::paired_lane::RemoteWorktree, HostRefusal> {
        self.inner
            .create_worktree(host_id, checkout, lane_key)
            .await
    }

    async fn launch_agent_pane(
        &self,
        host_id: &str,
        cwd: &str,
        lane: &ferryx_hub::agent_control::LaneLaunch,
    ) -> Result<ferryx_hub::agent_control::LaunchedAgent, HostRefusal> {
        match &self.act {
            DuringLaunch::Pause(goal_id) => {
                let goal = goal_of(&self.pool, goal_id).await.unwrap().unwrap();
                transition_goal(
                    &self.pool,
                    &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
                    goal_id,
                    goal.revision,
                    RunState::Dispatching,
                    RunState::Paused,
                    Some("owner pause"),
                )
                .await
                .unwrap();
            }
            DuringLaunch::BreakStore => {
                sqlx::query(
                    "ALTER TABLE supervisor_project_hosts RENAME TO supervisor_project_hosts_gone",
                )
                .execute(&self.pool)
                .await
                .unwrap();
            }
        }
        self.inner.launch_agent_pane(host_id, cwd, lane).await
    }

    async fn check_capability(&self, host_id: &str) -> Result<(), HostRefusal> {
        self.inner.check_capability(host_id).await
    }

    async fn run_command(
        &self,
        host_id: &str,
        cwd: &str,
        argv: &[String],
        timeout: std::time::Duration,
    ) -> Result<ferryx_hub::paired_lane::CommandRun, HostRefusal> {
        self.inner.run_command(host_id, cwd, argv, timeout).await
    }

    async fn read_file(
        &self,
        host_id: &str,
        cwd: &str,
        path: &str,
        max_bytes: u64,
    ) -> Result<Vec<u8>, HostRefusal> {
        self.inner.read_file(host_id, cwd, path, max_bytes).await
    }
}

async fn dispatch_state(pool: &SqlitePool, request_id: &str) -> String {
    sqlx::query_scalar("SELECT state FROM supervisor_dispatches WHERE request_id = ?")
        .bind(request_id)
        .fetch_one(pool)
        .await
        .unwrap()
}

/// An owner pause that lands while the host opens the agent pane: the claim is released and
/// nothing is typed, then or on a later pass.
#[tokio::test]
async fn an_owner_pause_between_claim_and_transmit_sends_nothing() {
    let pool = owner_pool().await;
    let (goal_id, request_id, _) = admit(&pool, "m-1").await;
    let control = Arc::new(RecordingControl::observing());
    let host = Arc::new(ActingHost {
        inner: self::host(),
        pool: pool.clone(),
        act: DuringLaunch::Pause(goal_id.clone()),
    });
    let dispatcher = dispatcher(&pool, control.clone());
    let drained = scoped(host.clone(), dispatcher.drain()).await;
    assert!(
        matches!(
            drained.as_slice(),
            [DispatchResult::Held { state: RunState::Paused, detail, .. }]
                if detail.starts_with("LANE_PAUSED")
        ),
        "{drained:?}"
    );
    assert!(
        sends(&control).is_empty(),
        "a paused goal is never transmitted to"
    );
    assert_eq!(dispatch_state(&pool, &request_id).await, "released");
    let goal = goal_of(&pool, &goal_id).await.unwrap().unwrap();
    assert_eq!(goal.run_state, RunState::Paused);
    assert!(scoped(host, dispatcher.drain()).await.is_empty());
    assert!(sends(&control).is_empty());
}

/// A store error after the claim and before the transmit releases the claim, holds the goal
/// and sends nothing.
#[tokio::test]
async fn a_store_error_after_the_claim_releases_it_and_sends_nothing() {
    use ferryx_hub::supervisor::dispatcher::DISPATCH_FAILED;
    let pool = owner_pool().await;
    let (goal_id, request_id, _) = admit(&pool, "m-1").await;
    let control = Arc::new(RecordingControl::observing());
    let host = Arc::new(ActingHost {
        inner: self::host(),
        pool: pool.clone(),
        act: DuringLaunch::BreakStore,
    });
    let drained = scoped(host, dispatcher(&pool, control.clone()).drain()).await;
    assert!(
        matches!(
            drained.as_slice(),
            [DispatchResult::Held { state: RunState::Degraded, detail, .. }]
                if detail.starts_with(DISPATCH_FAILED)
        ),
        "{drained:?}"
    );
    assert!(sends(&control).is_empty());
    assert_eq!(
        dispatch_state(&pool, &request_id).await,
        "released",
        "no claim is left behind"
    );
    let goal = goal_of(&pool, &goal_id).await.unwrap().unwrap();
    assert_eq!(goal.run_state, RunState::Degraded);
}

/// A pane that opened on the host but must not get its brief (an unanswerable trust dialog,
/// an unverified model) is bound to the goal, so it is not launched again, and nothing is
/// typed into it.
#[tokio::test]
async fn a_lane_held_after_its_pane_opened_binds_the_pane_and_types_nothing() {
    let pool = owner_pool().await;
    let (goal_id, request_id, _) = admit(&pool, "m-1").await;
    let control = Arc::new(RecordingControl::observing());
    let host = host();
    *host.hold.lock().unwrap() =
        Some("the trust dialog names /elsewhere, not the hub's worktree".into());
    let drained = scoped(host, dispatcher(&pool, control.clone()).drain()).await;
    assert!(
        matches!(
            drained.as_slice(),
            [DispatchResult::Held { state: RunState::AwaitingOwner, detail, .. }]
                if detail.starts_with(ferryx_hub::agent_control::LANE_LAUNCH_HELD)
                    && detail.contains("names /elsewhere")
                    && detail.contains("remote-pane")
        ),
        "{drained:?}"
    );
    assert!(
        sends(&control).is_empty(),
        "nothing is typed into a held pane"
    );
    assert_eq!(dispatch_state(&pool, &request_id).await, "released");
    assert_eq!(
        goal_of(&pool, &goal_id).await.unwrap().unwrap().run_state,
        RunState::AwaitingOwner
    );
    let binding = execution_binding_of(&pool, &goal_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(binding.provider_session_id.as_deref(), Some("remote-pane"));
}

/// The pane opened and the hub failed while recording it: neither the run row nor the binding
/// names it, and no second pane is launched beside it without the owner.
#[tokio::test]
async fn a_launched_pane_whose_binding_was_not_written_launches_no_second_one() {
    let pool = owner_pool().await;
    let (goal_id, _, _) = admit(&pool, "m-1").await;
    sqlx::query(
        "CREATE TRIGGER cut BEFORE UPDATE ON supervisor_execution_bindings
           WHEN NEW.provider_session_id IS NOT NULL
         BEGIN SELECT RAISE(ABORT, 'cut'); END",
    )
    .execute(&pool)
    .await
    .unwrap();
    let control = Arc::new(RecordingControl::observing());
    let host = host();
    let dispatcher = dispatcher(&pool, control.clone());
    scoped(host.clone(), dispatcher.drain()).await;
    let recorded: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM supervisor_goal_runs WHERE fap_thread IS NOT NULL",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(recorded, 0);
    sqlx::query("DROP TRIGGER cut")
        .execute(&pool)
        .await
        .unwrap();
    scoped(host.clone(), dispatcher.sweep()).await;
    scoped(host.clone(), dispatcher.drain()).await;
    let launches = host
        .calls()
        .iter()
        .filter(|call| call.starts_with("launch "))
        .count();
    assert_eq!(launches, 1);
    assert!(sends(&control).is_empty());
    let asked: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM work_blocks
          WHERE goal_id = ? AND kind = 'owner_decision' AND closed_at_ms IS NULL",
    )
    .bind(&goal_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(asked, 1);
}
