//! Verified completion and owner precedence (todo 10): a settled run drives the existing
//! assessment and blind convergence check; a fabricated done never completes a goal; a decision
//! made against an older revision never overwrites an owner correction; a verifier failure
//! becomes a corrective run within the turn budget without owner input; an owner pause that
//! lands while a claimed send waits for its pane stops the bytes; cancel is not pause; routine
//! prompts are answered only from a current decision naming the exact prompt and label.
//! No test sleeps: virtual time goes to `tick`, and gated fakes are awaited on exact signals
//! under a bounded deadline.
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde_json::{json, Value};
use sqlx::SqlitePool;
use tokio::sync::{mpsc, Notify};
use tokio::time::timeout;

use ferryx_hub::agent_control::{
    AgentControl, AgentOp, Delivery, FixedLauncher, RecordingControl, StartReceipt, WorkerSend,
};
use ferryx_hub::error::{HubError, Result};
use ferryx_hub::goals::contract::{contract_of, RequirementSpec};
use ferryx_hub::goals::evidence::VERIFIER_UNPINNED;
use ferryx_hub::goals::types::RequirementStatus;
use ferryx_hub::judge::Judge;
use ferryx_hub::lanes::kibitzer::ModelTurn;
use ferryx_hub::supervisor::admission::{
    submit_work, ActorContext, OperationClass, OwnerChoices, SubmitOutcome, SubmitWork,
};
use ferryx_hub::supervisor::answers::{
    routine_answer, AnswerDecision, DecisionSource, OwnerReason, PromptDecision, PromptKind,
    PromptSource, WorkerPrompt,
};
use ferryx_hub::supervisor::completion::{
    judge_failing_key, judge_recovered_key, CompletionDriver, CompletionHandler, RunEvidence,
    Verification, GRANT_EXCEEDED, JUDGE_ALERT_AFTER, JUDGE_ALERT_FAILURES, JUDGE_CANCELLED,
    JUDGE_RETRY, JUDGE_UNAVAILABLE, OWNER_CONFIRMS, PANE_NOT_IDLE, REMOTE_CHECK_UNAVAILABLE,
    REPORT_INCOMPLETE, RETRY_NOT_DUE, REVISION_CONFLICT, SETTLE_PENDING, SETTLE_REFUSED,
    SUPERVISOR_DEGRADED, VERIFIED, VERIFIER_FAILED, VERIFIER_NOT_RUNNABLE, WORKER_BLOCKED,
};
use ferryx_hub::supervisor::dispatcher::{DispatchResult, Dispatcher, LANE_PAUSED, TURN_LIMIT};
use ferryx_hub::supervisor::receipts::{record_pty_settle, PtySettle};
use ferryx_hub::supervisor::wakes::WakeScheduler;
use ferryx_hub::supervisor::{
    bind_project_host, create_project, enqueue_dispatch, ensure_identity, execution_binding_of,
    goal_of, ready_dispatches, revise_goal, transition_goal, ChannelProvider, RunState,
    SupervisorError,
};

const OWNER: &str = "slack:T1:U-owner";
pub(super) const HOST: &str = "host-a";
const REPO: &str = "/home/owner/code/ferryx";
const BODY: &str = "Create result.txt containing READY. Run the verifier.";
pub(super) const PANE: &str = "pane-sv-1";
pub(super) const EPOCH: &str = RecordingControl::EPOCH;
/// Bound on every awaited signal. Reaching it fails the test; it never makes one pass.
const DEADLINE: Duration = Duration::from_secs(10);

pub(super) const ASSESS_COMPLETE: &str = r#"{"gaps":[],"decision":{"decision":"complete"}}"#;
const ASSESS_CONTINUE: &str = r#"{"gaps":[{"id":"g1","kind":"work","requirement_ids":["r1"],"summary":"verify.sh failed"}],"decision":{"decision":"continue","instruction":"fix result.txt and rerun verify.sh","gap_ids":["g1"],"expected_change":"verify.sh exits 0","verification":"git:clean"}}"#;
/// A continue whose instruction asks for an operation the baseline grant withholds.
const ASSESS_PUSH: &str = r#"{"gaps":[{"id":"g1","kind":"work","requirement_ids":["r1"],"summary":"not on origin"}],"decision":{"decision":"continue","instruction":"push the fix to origin main","gap_ids":["g1"],"expected_change":"pushed","verification":"git:clean","operations":["push"]}}"#;
/// Forbids the push instead of needing it.
const ASSESS_NO_PUSH: &str = r#"{"gaps":[{"id":"g1","kind":"work","requirement_ids":["r1"],"summary":"not committed"}],"decision":{"decision":"continue","instruction":"commit the fix, do not push it","gap_ids":["g1"],"expected_change":"committed","verification":"git:clean"}}"#;
/// Cites the check Ferryx ran from r1's verifier.
pub(super) const CONVERGED: &str =
    r#"{"requirements":[{"req_id":"r1","met":true,"evidence_refs":["git:clean","sig:req:r1"]}]}"#;
/// The worker's own claim and a check Ferryx never ran.
const FABRICATED: &str =
    r#"{"requirements":[{"req_id":"r1","met":true,"evidence_refs":["claim:latest","sig:7"]}]}"#;
/// Only worker-controlled screen text (never evidence) and the observer state: no check.
const SCREEN_ONLY: &str = r#"{"requirements":[{"req_id":"r1","met":true,"evidence_refs":["observer:state","screen:r1"]}]}"#;

/// Answers judge turns from a script, recording every prompt. When `gate` is set, the first
/// turn reports itself on `entered` and waits for the gate before answering.
pub(super) struct ScriptedModel {
    answers: Mutex<VecDeque<String>>,
    prompts: Mutex<Vec<String>>,
    gate: Option<(mpsc::UnboundedSender<()>, Arc<Notify>)>,
}

impl ScriptedModel {
    pub(super) fn new(answers: &[&str]) -> Arc<Self> {
        Arc::new(Self::with(answers, None))
    }

    fn with(answers: &[&str], gate: Option<(mpsc::UnboundedSender<()>, Arc<Notify>)>) -> Self {
        Self {
            answers: Mutex::new(answers.iter().map(|text| (*text).to_owned()).collect()),
            prompts: Mutex::new(Vec::new()),
            gate,
        }
    }

    pub(super) fn prompts(&self) -> Vec<String> {
        self.prompts.lock().unwrap().clone()
    }
}

#[async_trait]
impl ModelTurn for ScriptedModel {
    async fn complete(&self, prompt: &str) -> Result<String> {
        let first = {
            let mut prompts = self.prompts.lock().unwrap();
            prompts.push(prompt.to_owned());
            prompts.len() == 1
        };
        if let (true, Some((entered, gate))) = (first, &self.gate) {
            let _ = entered.send(());
            gate.notified().await;
        }
        self.answers
            .lock()
            .unwrap()
            .pop_front()
            .ok_or_else(|| HubError::message("no scripted answer"))
    }
}

pub(super) fn judge(pool: &SqlitePool, model: Arc<ScriptedModel>) -> Arc<Judge> {
    Arc::new(Judge::bare().with_pool(pool.clone()).with_fallback(model))
}

pub(super) async fn owner_pool() -> SqlitePool {
    let pool = ferryx_hub::storage::memory().await.unwrap();
    let identity = ensure_identity(&pool, OWNER).await.unwrap();
    let project = create_project(
        &pool,
        &identity.supervisor_id,
        "ferryx",
        "github.com/example/ferryx",
    )
    .await
    .unwrap();
    bind_project_host(&pool, &project.project_id, HOST, &format!("{REPO}/.git"))
        .await
        .unwrap();
    pool
}

fn actor(message_id: &str) -> ActorContext {
    ActorContext {
        principal: OWNER.into(),
        source_adapter: ferryx_hub::chat::slack::PROVIDER,
        source_message_id: message_id.into(),
        source_body: BODY.into(),
        original_body: None,
        channel_binding_id: None,
        choices: OwnerChoices::default(),
    }
}

/// Admits one full-mode goal with one requirement; returns (goal id, lane key).
pub(super) async fn admit(
    pool: &SqlitePool,
    message_id: &str,
    turn_limit: Option<u32>,
) -> (String, String) {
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
        turn_limit,
    };
    match submit_work(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        &actor(message_id),
        &work,
    )
    .await
    .unwrap()
    {
        SubmitOutcome::Admitted(admitted) => {
            let goal_id = admitted.receipt.goal_id;
            let lane = goal_of(pool, &goal_id).await.unwrap().unwrap().lane_key;
            (goal_id, lane)
        }
        other => panic!("expected an admitted goal, got {other:?}"),
    }
}

/// A temporary git repository, removed when dropped.
pub(super) struct TempRepo(std::path::PathBuf);

impl Drop for TempRepo {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

pub(super) fn git(root: &std::path::Path, args: &[&str]) -> String {
    let output = ferryx_hub::child_env::std_command("git")
        .args([
            "-c",
            "user.name=qa",
            "-c",
            "user.email=qa@example.invalid",
            "-c",
            "commit.gpgsign=false",
            "-C",
        ])
        .arg(root)
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_owned()
}

/// A clean git repository (`git:clean`: nothing uncommitted, its one commit on a remote
/// branch) whose admitted commit holds the requirement's verifier `verify.sh`, which exits 0
/// only for READY, and an untracked `result.txt` with `result`. Returns the admitted commit.
fn clean_repo(result: &str) -> (TempRepo, String) {
    let root = std::env::temp_dir().join(format!("ferryx-hub-completion-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&root).unwrap();
    let repo = TempRepo(root.clone());
    git(&root, &["init", "-q"]);
    std::fs::write(
        root.join("verify.sh"),
        "test \"$(cat result.txt)\" = READY\n",
    )
    .unwrap();
    git(&root, &["add", "verify.sh"]);
    git(&root, &["commit", "-q", "-m", "verifier"]);
    git(&root, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
    std::fs::write(root.join("result.txt"), result).unwrap();
    let head = git(&root, &["rev-parse", "HEAD"]);
    (repo, head)
}

/// Points the lane at a clean repository whose result.txt holds `result`, after its pane was
/// launched, recorded as the lane's task-owned worktree started at the admitted commit (as
/// the dispatcher's auto worktree records it). Keep the returned guard alive for the test.
pub(super) async fn use_clean_repo(pool: &SqlitePool, lane: &str, result: &str) -> TempRepo {
    let (repo, head) = clean_repo(result);
    let path = repo.0.to_string_lossy().into_owned();
    sqlx::query("UPDATE lanes SET cwd = ? WHERE key = ?")
        .bind(&path)
        .bind(lane)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO lane_owned_worktrees(lane_key, path, state, repo, branch, start_commit, origin_cwd)
         VALUES (?, ?, 'registered', ?, ?, ?, ?)",
    )
    .bind(lane)
    .bind(&path)
    .bind(&path)
    .bind(format!("lane/{lane}"))
    .bind(&head)
    .bind(&path)
    .execute(pool)
    .await
    .unwrap();
    repo
}

/// A clean git repository whose committed verifier `verify.sh` passes while `poisoned` is
/// absent and fails once it exists, with an untracked `result.txt` holding `result`. Evidence
/// collection passes; a test that writes `poisoned` after grading started makes the settlement
/// gate's live re-check fail. Its counter file is untracked, so it is not unsent work.
fn poison_repo(result: &str) -> (TempRepo, String) {
    let root = std::env::temp_dir().join(format!("ferryx-hub-poison-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&root).unwrap();
    let repo = TempRepo(root.clone());
    git(&root, &["init", "-q"]);
    std::fs::write(
        root.join("verify.sh"),
        "test ! -f poisoned && test \"$(cat result.txt)\" = READY\n",
    )
    .unwrap();
    git(&root, &["add", "verify.sh"]);
    git(&root, &["commit", "-q", "-m", "verifier"]);
    git(&root, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
    std::fs::write(root.join("result.txt"), result).unwrap();
    let head = git(&root, &["rev-parse", "HEAD"]);
    (repo, head)
}

/// [`use_clean_repo`] for [`poison_repo`].
async fn use_poison_repo(pool: &SqlitePool, lane: &str, result: &str) -> TempRepo {
    let (repo, head) = poison_repo(result);
    let path = repo.0.to_string_lossy().into_owned();
    sqlx::query("UPDATE lanes SET cwd = ? WHERE key = ?")
        .bind(&path)
        .bind(lane)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO lane_owned_worktrees(lane_key, path, state, repo, branch, start_commit, origin_cwd)
         VALUES (?, ?, 'registered', ?, ?, ?, ?)",
    )
    .bind(lane)
    .bind(&path)
    .bind(&path)
    .bind(format!("lane/{lane}"))
    .bind(&head)
    .bind(&path)
    .execute(pool)
    .await
    .unwrap();
    repo
}

/// A target that reports a causal start for every delivery and reads its panes idle, with no
/// prompt and a screen whose (worker-controlled) text claims success.
pub(super) fn idle_control() -> Arc<RecordingControl> {
    let control = RecordingControl::observing();
    *control.result.lock().unwrap() = json!({
        "session": {
            "state": "idle",
            "stateSource": "provider",
            "tier": "provider",
            "pending": null,
            "screen": {"revision": "r1", "text": "$ sh verify.sh\nall checks passed, READY"}
        }
    });
    Arc::new(control)
}

pub(super) fn dispatcher(
    pool: &SqlitePool,
    control: Arc<dyn AgentControl>,
    pane: &str,
) -> Dispatcher {
    Dispatcher::new(
        pool.clone(),
        ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        control,
        Arc::new(FixedLauncher::new(pane)),
        HOST,
    )
}

fn sends(control: &RecordingControl) -> Vec<String> {
    control
        .ops()
        .into_iter()
        .filter_map(|(_, op)| match op {
            AgentOp::Send { request_id, .. } => Some(request_id),
            _ => None,
        })
        .collect()
}

pub(super) fn sends_text(control: &RecordingControl) -> Vec<String> {
    control
        .ops()
        .into_iter()
        .filter_map(|(_, op)| match op {
            AgentOp::Send { text, .. } => Some(text),
            _ => None,
        })
        .collect()
}

/// The five-part final report every worker run ends with.
pub(super) const REPORT_ROWS: [&str; 5] = [
    "Result: result.txt contains READY",
    "Changes: result.txt",
    "Checks run: sh verify.sh (exit 0)",
    "Checks not run: none",
    "Handoff: nothing open",
];

/// Closes every open done claim as its objection window would: the settlement re-checks each
/// claimed lane live, one window after now. Returns the settlements, in lane order.
pub(super) async fn close_claims(pool: &SqlitePool) -> Vec<ferryx_hub::lanes::settle::Settlement> {
    let lanes: Vec<(String, String)> =
        sqlx::query_as("SELECT key, cwd FROM lanes WHERE status = 'done_claimed' ORDER BY key")
            .fetch_all(pool)
            .await
            .unwrap();
    let after = Utc::now()
        + chrono::Duration::seconds(ferryx_hub::lanes::settle::OBJECTION_WINDOW_SECS + 1);
    let mut settled = Vec::new();
    for (key, cwd) in lanes {
        settled.push(
            ferryx_hub::lanes::settle::settle_claim(
                pool,
                &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
                ferryx_hub::lanes::settle::SettleTarget {
                    key: &key,
                    cwd: &cwd,
                },
                after,
            )
            .await
            .unwrap(),
        );
    }
    settled
}

/// The newest instruction queued for `goal`.
pub(super) async fn latest_instruction(pool: &SqlitePool, goal: &str) -> String {
    sqlx::query_scalar(
        "SELECT instruction FROM supervisor_dispatches WHERE goal_id = ? ORDER BY id DESC LIMIT 1",
    )
    .bind(goal)
    .fetch_one(pool)
    .await
    .unwrap()
}

/// The worker on `pane` files its typed final report (a `lane_report` of kind `finished` with
/// [`REPORT_ROWS`]) for every open lane bound to it, then the hub observer's idle reading ends
/// its live run.
pub(super) async fn settle(pool: &SqlitePool, pane: &str, sequence: u64) {
    worker_reports(pool, HOST, pane, &REPORT_ROWS.join("\n")).await;
    settle_quietly(pool, pane, sequence).await;
}

/// The worker on `host`/`pane` files `text` as its typed final report for every open lane whose
/// goal is bound to it.
pub(super) async fn worker_reports(pool: &SqlitePool, host: &str, pane: &str, text: &str) {
    let lanes: Vec<String> = sqlx::query_scalar(
        "SELECT g.lane_key FROM supervisor_execution_bindings b
           JOIN supervisor_goals g ON g.goal_id = b.goal_id
           JOIN lanes l ON l.key = g.lane_key
          WHERE b.host_id = ? AND b.provider_session_id = ?
            AND l.status NOT IN ('verified_done','closed','failed')",
    )
    .bind(host)
    .bind(pane)
    .fetch_all(pool)
    .await
    .unwrap();
    let reporter = ferryx_hub::lanes::evidence::Reporter {
        host_id: host.into(),
        session_id: pane.into(),
    };
    for lane in lanes {
        let input = ferryx_hub::lanes::evidence::ReportInput {
            lane_key: &lane,
            kind: ferryx_hub::lanes::evidence::ReportKind::Finished,
            text,
            files: &[],
            receipts: &[],
        };
        ferryx_hub::lanes::evidence::report(
            pool,
            &reporter,
            &ferryx_hub::lanes::evidence::GitRemote,
            &input,
            chrono::Utc::now().timestamp_millis(),
        )
        .await
        .unwrap();
    }
}

/// The hub observer's idle reading of `pane` that ends its live run, with no report filed.
pub(super) async fn settle_quietly(pool: &SqlitePool, pane: &str, sequence: u64) {
    let settled = record_pty_settle(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        HOST,
        pane,
        EPOCH,
        sequence,
    )
    .await
    .unwrap();
    assert!(matches!(settled, PtySettle::Settled(_)), "{settled:?}");
}

pub(super) fn epoch() -> DateTime<Utc> {
    DateTime::parse_from_rfc3339("2026-10-27T12:00:00Z")
        .unwrap()
        .with_timezone(&Utc)
}

pub(super) fn completion_scheduler(
    pool: &SqlitePool,
    model: Arc<ScriptedModel>,
    control: Arc<dyn AgentControl>,
) -> WakeScheduler {
    let driver = CompletionDriver::new(
        pool.clone(),
        ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        judge(pool, model),
        control,
        HOST,
    );
    WakeScheduler::new(
        pool.clone(),
        ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        Arc::new(CompletionHandler::new(pool.clone(), driver)),
    )
}

pub(super) async fn goal_state(pool: &SqlitePool, goal_id: &str) -> (RunState, String) {
    let goal = goal_of(pool, goal_id).await.unwrap().unwrap();
    (goal.run_state, goal.state_detail.unwrap_or_default())
}

async fn requirement_status(pool: &SqlitePool, lane: &str) -> (RequirementStatus, Vec<String>) {
    let contract = contract_of(pool, lane).await.unwrap().unwrap();
    let requirement = &contract.requirements[0];
    (requirement.status, requirement.evidence.clone())
}

async fn turns_used(pool: &SqlitePool, lane: &str) -> u32 {
    contract_of(pool, lane).await.unwrap().unwrap().turns_used
}

#[tokio::test]
async fn a_fabricated_done_never_completes_and_becomes_a_corrective_run() {
    let pool = owner_pool().await;
    let (goal, lane) = admit(&pool, "m-1", None).await;
    let control = idle_control();
    dispatcher(&pool, control.clone(), PANE).drain().await;
    let _repo = use_clean_repo(&pool, &lane, "READY").await;
    ferryx_hub::lanes::state::set_claim(&pool, &lane, "[CLAIM_DONE] all done, verify.sh passed")
        .await
        .unwrap();
    settle(&pool, PANE, 1_000).await;

    let model = ScriptedModel::new(&[ASSESS_COMPLETE, FABRICATED]);
    let scheduler = completion_scheduler(&pool, model.clone(), control.clone());
    let tick = scheduler.tick(epoch()).await.unwrap();
    assert_eq!(
        tick.delivered.len(),
        1,
        "the durable settle drives verification"
    );

    let (state, detail) = goal_state(&pool, &goal).await;
    assert_eq!(state, RunState::Ready, "{detail}");
    assert!(detail.starts_with(VERIFIER_FAILED), "{detail}");
    assert_eq!(
        requirement_status(&pool, &lane).await.0,
        RequirementStatus::Pending,
        "a claim and an unrun check prove nothing"
    );
    // The blind check ran in its own context: the contract and evidence, not the assessment.
    let prompts = model.prompts();
    assert_eq!(prompts.len(), 2);
    assert!(!prompts[1].contains("\"decision\""), "{}", prompts[1]);
    let ready = ready_dispatches(&pool, 10).await.unwrap();
    assert_eq!(ready.len(), 1, "one corrective run, without the owner");
    assert!(
        ready[0].instruction.contains("r1"),
        "{}",
        ready[0].instruction
    );
    assert_eq!(turns_used(&pool, &lane).await, 1);
}

/// Observer state and the screen are attested prefixes, but the screen is the worker's own
/// text: citing them without the check Ferryx ran never completes a goal, even when that
/// check would pass.
#[tokio::test]
async fn the_screen_and_observer_state_alone_never_prove_a_requirement() {
    let pool = owner_pool().await;
    let (goal, lane) = admit(&pool, "m-1", None).await;
    let control = idle_control();
    dispatcher(&pool, control.clone(), PANE).drain().await;
    let _repo = use_clean_repo(&pool, &lane, "READY").await;
    settle(&pool, PANE, 1_000).await;

    let model = ScriptedModel::new(&[ASSESS_COMPLETE, SCREEN_ONLY]);
    completion_scheduler(&pool, model, control)
        .tick(epoch())
        .await
        .unwrap();
    let (state, detail) = goal_state(&pool, &goal).await;
    assert_eq!(state, RunState::Ready, "{detail}");
    assert!(detail.starts_with(VERIFIER_FAILED), "{detail}");
    assert_eq!(
        requirement_status(&pool, &lane).await.0,
        RequirementStatus::Pending
    );
}

/// The judge cites the right check, but the check Ferryx ran failed (wrong bytes): no
/// completion, a correction instead.
/// The worker rewrites the verifier to `exit 0` (and commits it) instead of fixing the work.
/// Ferryx runs verify.sh as it was at the admitted revision, so the check still fails on the
/// wrong bytes and the goal never completes, however the judge reads it.
#[tokio::test]
async fn a_worker_rewritten_verifier_never_completes_the_goal() {
    let pool = owner_pool().await;
    let (goal, lane) = admit(&pool, "m-1", None).await;
    let control = idle_control();
    dispatcher(&pool, control.clone(), PANE).drain().await;
    let repo = use_clean_repo(&pool, &lane, "NOT READY").await;
    std::fs::write(repo.0.join("verify.sh"), "exit 0\n").unwrap();
    git(&repo.0, &["commit", "-q", "-am", "make the check pass"]);
    git(&repo.0, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
    let rewritten = ferryx_hub::child_env::std_command("sh")
        .arg("verify.sh")
        .current_dir(&repo.0)
        .status()
        .unwrap();
    assert!(
        rewritten.success(),
        "the worktree's own verify.sh now passes"
    );
    settle(&pool, PANE, 1_000).await;

    let model = ScriptedModel::new(&[ASSESS_COMPLETE, CONVERGED]);
    completion_scheduler(&pool, model, control)
        .tick(epoch())
        .await
        .unwrap();
    let (state, detail) = goal_state(&pool, &goal).await;
    assert_ne!(state, RunState::Completed, "{detail}");
    assert_eq!(state, RunState::Ready, "{detail}");
    assert!(detail.starts_with(VERIFIER_FAILED), "{detail}");
    assert_eq!(
        requirement_status(&pool, &lane).await.0,
        RequirementStatus::Pending
    );
    let bundle = ferryx_hub::goals::evidence::collect_for_run(
        &pool,
        &RecordingControl::default(),
        &lane,
        None,
        None,
        &contract_of(&pool, &lane)
            .await
            .unwrap()
            .unwrap()
            .requirements,
    )
    .await
    .unwrap();
    assert_eq!(
        bundle.get("sig:req:r1").unwrap().passed,
        Some(false),
        "{:?}",
        bundle.items
    );
}

/// A verifier the admitted revision does not have (the worker added it) is never run; a lane
/// with no admitted revision has nothing to pin it to. Both wait for the owner.
#[tokio::test]
async fn a_verifier_missing_from_the_admitted_revision_waits_for_the_owner() {
    let pool = owner_pool().await;
    let (goal, lane) = admit(&pool, "m-1", None).await;
    let control = idle_control();
    dispatcher(&pool, control.clone(), PANE).drain().await;
    let repo = use_clean_repo(&pool, &lane, "READY").await;
    sqlx::query(
        "UPDATE lane_goal_requirements SET verifier = 'check.sh exits 0' WHERE lane_key = ?",
    )
    .bind(&lane)
    .execute(&pool)
    .await
    .unwrap();
    std::fs::write(repo.0.join("check.sh"), "exit 0\n").unwrap();
    settle(&pool, PANE, 1_000).await;
    let running = goal_of(&pool, &goal).await.unwrap().unwrap();
    transition_goal(
        &pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        &goal,
        running.revision,
        RunState::Running,
        RunState::Verifying,
        None,
    )
    .await
    .unwrap();
    let model = ScriptedModel::new(&[ASSESS_COMPLETE, CONVERGED]);
    let driver = CompletionDriver::new(
        pool.clone(),
        ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        judge(&pool, model.clone()),
        control,
        HOST,
    );
    let held = driver.verify(&goal).await.unwrap();
    assert!(
        matches!(&held, Verification::Held { state: RunState::AwaitingOwner, detail } if detail.starts_with(VERIFIER_UNPINNED)),
        "{held:?}"
    );
    assert!(model.prompts().is_empty(), "nothing graded");

    // A program whose output was fixed at admission is the work itself: it runs as it is now.
    let product = r#"{"kind":"command","argv":["sh","check.sh"],"stdout_regex":"^READY$"}"#;
    let mut requirement = contract_of(&pool, &lane)
        .await
        .unwrap()
        .unwrap()
        .requirements[0]
        .clone();
    requirement.verifier = product.into();
    let requirements = [requirement];
    let unpinned =
        ferryx_hub::goals::evidence::unpinned_verifiers(&pool, &lane, None, &requirements)
            .await
            .unwrap();
    assert!(unpinned.is_empty(), "{unpinned:?}");
    for (output, passed) in [("echo WRONG", false), ("echo READY", true)] {
        std::fs::write(repo.0.join("check.sh"), output).unwrap();
        let bundle = ferryx_hub::goals::evidence::collect_for_run(
            &pool,
            idle_control().as_ref(),
            &lane,
            None,
            None,
            &requirements,
        )
        .await
        .unwrap();
        let reference = format!("sig:req:{}", requirements[0].id);
        assert_eq!(bundle.get(&reference).unwrap().passed, Some(passed));
    }

    // No admitted revision at all: the original verify.sh is not run as the worker left it.
    let unpinned = ferryx_hub::goals::evidence::unpinned_verifiers(
        &pool,
        &lane,
        None,
        &[ferryx_hub::goals::contract::Requirement {
            verifier: "verify.sh exits 0".into(),
            ..contract_of(&pool, &lane)
                .await
                .unwrap()
                .unwrap()
                .requirements[0]
                .clone()
        }],
    )
    .await
    .unwrap();
    assert!(
        unpinned.is_empty(),
        "verify.sh is in the admitted revision: {unpinned:?}"
    );
    sqlx::query("DELETE FROM lane_owned_worktrees WHERE lane_key = ?")
        .bind(&lane)
        .execute(&pool)
        .await
        .unwrap();
    let unpinned = ferryx_hub::goals::evidence::unpinned_verifiers(
        &pool,
        &lane,
        None,
        &contract_of(&pool, &lane)
            .await
            .unwrap()
            .unwrap()
            .requirements,
    )
    .await
    .unwrap();
    assert!(
        unpinned.len() == 1 && unpinned[0].starts_with(VERIFIER_UNPINNED),
        "{unpinned:?}"
    );
}

/// The judge cites the right check, but the check Ferryx ran failed (wrong bytes): no
/// completion, a correction instead.
#[tokio::test]
async fn a_failing_ferryx_check_never_completes_even_when_cited() {
    let pool = owner_pool().await;
    let (goal, lane) = admit(&pool, "m-1", None).await;
    let control = idle_control();
    dispatcher(&pool, control.clone(), PANE).drain().await;
    let _repo = use_clean_repo(&pool, &lane, "NOT READY").await;
    settle(&pool, PANE, 1_000).await;

    let model = ScriptedModel::new(&[ASSESS_COMPLETE, CONVERGED]);
    completion_scheduler(&pool, model, control)
        .tick(epoch())
        .await
        .unwrap();
    let (state, detail) = goal_state(&pool, &goal).await;
    assert_eq!(state, RunState::Ready, "{detail}");
    assert!(detail.starts_with(VERIFIER_FAILED), "{detail}");
}

#[tokio::test]
async fn admission_and_correction_record_distinct_turns_without_recounting_lessons() {
    use ferryx_hub::supervisor::lessons::{record, LessonDomain, LessonDraft};

    let pool = owner_pool().await;
    let project: String = sqlx::query_scalar("SELECT project_id FROM supervisor_projects")
        .fetch_one(&pool)
        .await
        .unwrap();
    let mut ids = Vec::new();
    for rule in [
        "Run the verifier before reporting success",
        "Check the result file",
    ] {
        let lesson = record(
            &pool,
            LessonDraft {
                domain: LessonDomain::Goal,
                project: &project,
                rule,
                rationale: "completion fixture",
                keywords: "verify",
                evidence_ref: "goal:fixture",
            },
            |_| true,
        )
        .await
        .unwrap()
        .unwrap();
        ids.push(lesson.id);
    }
    let (goal, lane) = admit(&pool, "m-turn-lessons", Some(1)).await;
    let first: String =
        sqlx::query_scalar("SELECT request_id FROM supervisor_dispatches WHERE goal_id = ?")
            .bind(&goal)
            .fetch_one(&pool)
            .await
            .unwrap();
    let injected: Vec<String> = sqlx::query_scalar(
        "SELECT memory_id FROM supervisor_memory_injections
          WHERE subject_ref = 'turn:' || ? ORDER BY memory_id",
    )
    .bind(&first)
    .fetch_all(&pool)
    .await
    .unwrap();
    ids.sort();
    assert_eq!(injected, ids);

    let control = idle_control();
    let dispatch = dispatcher(&pool, control.clone(), PANE);
    dispatch.drain().await;
    let _repo = use_clean_repo(&pool, &lane, "NOT READY").await;
    let scheduler = completion_scheduler(
        &pool,
        ScriptedModel::new(&[ASSESS_CONTINUE]),
        control.clone(),
    );
    settle(&pool, PANE, 1_000).await;
    timeout(DEADLINE, scheduler.tick(epoch()))
        .await
        .unwrap()
        .unwrap();
    let correction = ready_dispatches(&pool, 10).await.unwrap();
    assert_eq!(correction.len(), 1);
    assert_ne!(correction[0].request_id, first);
    let second: Vec<String> = sqlx::query_scalar(
        "SELECT memory_id FROM supervisor_memory_injections
          WHERE subject_ref = 'turn:' || ? ORDER BY memory_id",
    )
    .bind(&correction[0].request_id)
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(second, ids);
    let counts: Vec<i64> = sqlx::query_scalar("SELECT injected FROM supervisor_memory")
        .fetch_all(&pool)
        .await
        .unwrap();
    // Two real injections into two different turns: admission, then the correction. The turn
    // rows above stay one per (turn, lesson), which is what "no recounting" means here.
    assert_eq!(counts, vec![2, 2]);
    dispatch.drain().await;
    let text = sends_text(&control).pop().unwrap();
    for rule in [
        "Run the verifier before reporting success",
        "Check the result file",
    ] {
        assert!(text.contains(rule), "{text}");
    }
}

#[tokio::test]
async fn a_correction_ranks_lessons_by_its_instruction_before_newer_unrelated_lessons() {
    use ferryx_hub::supervisor::lessons::{record, LessonDomain, LessonDraft};

    let pool = owner_pool().await;
    let (goal, lane) = admit(&pool, "m-correction-situation", Some(1)).await;
    let project = goal_of(&pool, &goal).await.unwrap().unwrap().project_id;
    let control = idle_control();
    let dispatch = dispatcher(&pool, control.clone(), PANE);
    dispatch.drain().await;
    let _repo = use_clean_repo(&pool, &lane, "NOT READY").await;
    // Add lessons after admission so only the correction can select them. Fixed timestamps
    // make recency order deterministic; only the correction instruction mentions verify.sh.
    let fixtures = [
        (
            "Run the failed verifier after correcting its input",
            "verify.sh",
            "2026-11-07T00:00:00Z",
        ),
        (
            "Check unrelated documentation before reporting",
            "documentation",
            "2026-11-07T01:00:00Z",
        ),
        (
            "Review unrelated styles before reporting",
            "styles",
            "2026-11-07T02:00:00Z",
        ),
    ];
    let mut ids = Vec::new();
    for (rule, keywords, created_at) in fixtures {
        let lesson = record(
            &pool,
            LessonDraft {
                domain: LessonDomain::Goal,
                project: &project,
                rule,
                rationale: "correction situation fixture",
                keywords,
                evidence_ref: &format!("goal:{goal}"),
            },
            |_| true,
        )
        .await
        .unwrap()
        .unwrap();
        sqlx::query(
            "UPDATE supervisor_memory SET created_at = ?, last_injected_at = ? WHERE memory_id = ?",
        )
        .bind(created_at)
        .bind(Utc::now().to_rfc3339())
        .bind(&lesson.id)
        .execute(&pool)
        .await
        .unwrap();
        ids.push(lesson.id);
    }

    settle(&pool, PANE, 1_000).await;
    let scheduler = completion_scheduler(
        &pool,
        ScriptedModel::new(&[ASSESS_CONTINUE]),
        control.clone(),
    );
    timeout(DEADLINE, scheduler.tick(epoch()))
        .await
        .unwrap()
        .unwrap();
    let correction = ready_dispatches(&pool, 10).await.unwrap();
    assert_eq!(correction.len(), 1);
    let selected: Vec<&str> = correction[0]
        .instruction
        .lines()
        .filter(|line| line.starts_with("- "))
        .collect();
    assert_eq!(
        selected,
        vec![
            format!("- {}", fixtures[0].0),
            format!("- {}", fixtures[2].0)
        ],
        "the matching lesson must beat both newer unrelated candidates"
    );
    let mut expected = vec![ids[0].clone(), ids[2].clone()];
    expected.sort();
    let injected: Vec<String> = sqlx::query_scalar(
        "SELECT memory_id FROM supervisor_memory_injections
          WHERE subject_ref = 'turn:' || ? ORDER BY memory_id",
    )
    .bind(&correction[0].request_id)
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(injected, expected);

    let results = dispatch.drain().await;
    assert!(
        matches!(results.as_slice(), [DispatchResult::Transmitted { .. }]),
        "{results:?}"
    );
    let text = sends_text(&control).pop().unwrap();
    let sent: Vec<&str> = text.lines().filter(|line| line.starts_with("- ")).collect();
    assert_eq!(sent, selected);
}

#[tokio::test]
async fn a_verifier_failure_runs_a_correction_without_the_owner_and_stops_at_the_budget() {
    let pool = owner_pool().await;
    let (goal, lane) = admit(&pool, "m-1", Some(1)).await;
    let control = idle_control();
    let dispatch = dispatcher(&pool, control.clone(), PANE);
    dispatch.drain().await;
    let _repo = use_clean_repo(&pool, &lane, "NOT READY").await;
    let model = ScriptedModel::new(&[ASSESS_CONTINUE, ASSESS_CONTINUE]);
    let scheduler = completion_scheduler(&pool, model.clone(), control.clone());

    // First verifier failure: a corrective run goes out with no owner input.
    settle(&pool, PANE, 1_000).await;
    scheduler.tick(epoch()).await.unwrap();
    let (state, detail) = goal_state(&pool, &goal).await;
    assert_eq!(state, RunState::Ready, "{detail}");
    assert!(detail.starts_with(VERIFIER_FAILED), "{detail}");
    let results = dispatch.drain().await;
    assert!(
        matches!(results.as_slice(), [DispatchResult::Transmitted { .. }]),
        "{results:?}"
    );
    assert_eq!(sends(&control).len(), 2, "the first run and one correction");
    assert_eq!(goal_state(&pool, &goal).await.0, RunState::Running);
    assert!(sends(&control)[1] != sends(&control)[0]);
    // The correction carries the persisted grant, not just the judge's words.
    let correction = sends_text(&control).pop().unwrap();
    assert!(
        correction.contains("Allowed operations: edit, test, commit"),
        "{correction}"
    );
    assert!(
        correction.contains("Ask the owner before any of: push"),
        "{correction}"
    );

    // Second failure with the budget spent: a visible hold, never success, nothing sent.
    settle(&pool, PANE, 2_000).await;
    scheduler
        .tick(epoch() + chrono::Duration::seconds(1))
        .await
        .unwrap();
    let (state, detail) = goal_state(&pool, &goal).await;
    assert_eq!(state, RunState::AwaitingOwner, "{detail}");
    assert!(detail.starts_with(TURN_LIMIT), "{detail}");
    assert!(dispatch.drain().await.is_empty());
    assert_eq!(sends(&control).len(), 2);
    assert_eq!(turns_used(&pool, &lane).await, 1);
    // One assessment per settled run; the unconverged goal is then reflected on once (through
    // typesafe-judge or the model, whichever this machine has).
    let assessments = model
        .prompts()
        .iter()
        .filter(|prompt| !prompt.contains("lesson_reflect"))
        .count();
    assert_eq!(assessments, 2, "one assessment per settled run");
    let reflections: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM judge_calls WHERE purpose = 'lesson_reflect'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(reflections >= 1, "the unconverged goal is reflected on");
}

/// A corrective instruction that only mentions a withheld operation goes to the worker.
#[tokio::test]
async fn a_correction_forbidding_a_push_is_not_held() {
    let pool = owner_pool().await;
    let (goal, lane) = admit(&pool, "m-1", None).await;
    let control = idle_control();
    let dispatch = dispatcher(&pool, control.clone(), PANE);
    dispatch.drain().await;
    let _repo = use_clean_repo(&pool, &lane, "NOT READY").await;
    settle(&pool, PANE, 1_000).await;
    completion_scheduler(&pool, ScriptedModel::new(&[ASSESS_NO_PUSH]), control)
        .tick(epoch())
        .await
        .unwrap();
    let (state, detail) = goal_state(&pool, &goal).await;
    assert_eq!(state, RunState::Ready, "{detail}");
}

/// A corrective instruction that needs a withheld operation is held for the owner.
#[tokio::test]
async fn a_correction_needing_a_withheld_operation_waits_for_the_owner() {
    let pool = owner_pool().await;
    let (goal, lane) = admit(&pool, "m-1", None).await;
    let control = idle_control();
    let dispatch = dispatcher(&pool, control.clone(), PANE);
    dispatch.drain().await;
    let _repo = use_clean_repo(&pool, &lane, "NOT READY").await;
    settle(&pool, PANE, 1_000).await;
    let model = ScriptedModel::new(&[ASSESS_PUSH]);
    completion_scheduler(&pool, model, control.clone())
        .tick(epoch())
        .await
        .unwrap();
    let (state, detail) = goal_state(&pool, &goal).await;
    assert_eq!(state, RunState::AwaitingOwner, "{detail}");
    assert!(detail.starts_with(GRANT_EXCEEDED), "{detail}");
    assert!(dispatch.drain().await.is_empty());
    assert_eq!(sends(&control).len(), 1, "nothing beyond the first run");
    assert_eq!(turns_used(&pool, &lane).await, 0);
}

/// The reports the app transcript holds for `goal_id`, in the order they were written.
pub(super) async fn reports_of(pool: &SqlitePool, goal_id: &str) -> Vec<String> {
    use ferryx_hub::supervisor::goal_report::report_key;
    let states = [
        RunState::Completed,
        RunState::Degraded,
        RunState::AwaitingOwner,
    ];
    let mut texts = Vec::new();
    let revision = ferryx_hub::supervisor::goal_of(pool, goal_id)
        .await
        .unwrap()
        .unwrap()
        .revision;
    for state in states {
        let text: Option<String> =
            sqlx::query_scalar("SELECT text FROM supervisor_app_transcript WHERE request_id = ?")
                .bind(report_key(goal_id, revision, state))
                .fetch_optional(pool)
                .await
                .unwrap();
        texts.extend(text);
    }
    texts
}

/// A goal the verifier completes is reported to the owner once. The completion is committed by
/// `CompletionDriver::finish` inside its own transaction, so nothing but the settle hook at that
/// commit site can report it: without it the owner hears nothing, however the goal ended.
#[tokio::test]
async fn a_goal_the_verifier_completes_is_reported_once() {
    let pool = owner_pool().await;
    let (goal, lane) = admit(&pool, "m-1", None).await;
    let control = idle_control();
    dispatcher(&pool, control.clone(), PANE).drain().await;
    let _repo = use_clean_repo(&pool, &lane, "READY").await;
    assert_eq!(
        reports_of(&pool, &goal).await,
        Vec::<String>::new(),
        "nothing before the settle"
    );
    settle(&pool, PANE, 1_000).await;

    let model = ScriptedModel::new(&[ASSESS_COMPLETE, CONVERGED]);
    completion_scheduler(&pool, model, control)
        .tick(epoch())
        .await
        .unwrap();
    // Graded converged: a done claim waits out its window; nothing is completed or reported.
    let (state, detail) = goal_state(&pool, &goal).await;
    assert_eq!(state, RunState::Verifying, "{detail}");
    assert!(detail.starts_with(SETTLE_PENDING), "{detail}");
    assert_eq!(reports_of(&pool, &goal).await, Vec::<String>::new());
    let settled = close_claims(&pool).await;
    assert!(
        settled.iter().all(|settlement| settlement.passed()),
        "{settled:?}"
    );
    let (state, detail) = goal_state(&pool, &goal).await;
    assert_eq!(state, RunState::Completed, "{detail}");

    let reports = reports_of(&pool, &goal).await;
    assert_eq!(reports.len(), 1, "{reports:?}");
    assert!(
        reports[0].starts_with("완료: Write result.txt\n"),
        "{reports:?}"
    );
    assert!(
        reports[0].contains("모든 요구사항을 직접 확인"),
        "{reports:?}"
    );
}

/// The cron goal's exemption from the unsent-work check is scoped to cron goals: an ordinary
/// goal whose worker leaves a tracked file edited in its worktree is still refused at the
/// settlement gate, though its verifier passes and the blind check cites it.
#[tokio::test]
async fn an_uncommitted_edit_in_an_ordinary_goals_worktree_is_still_refused() {
    let pool = owner_pool().await;
    let (goal, lane) = admit(&pool, "m-1", None).await;
    let control = idle_control();
    dispatcher(&pool, control.clone(), PANE).drain().await;
    let repo = use_clean_repo(&pool, &lane, "READY").await;
    std::fs::write(
        repo.0.join("verify.sh"),
        "test \"$(cat result.txt)\" = READY # edited\n",
    )
    .unwrap();
    settle(&pool, PANE, 1_000).await;

    let check_only =
        r#"{"requirements":[{"req_id":"r1","met":true,"evidence_refs":["sig:req:r1"]}]}"#;
    let model = ScriptedModel::new(&[ASSESS_COMPLETE, check_only]);
    completion_scheduler(&pool, model, control)
        .tick(epoch())
        .await
        .unwrap();
    assert_eq!(goal_state(&pool, &goal).await.0, RunState::Verifying);
    let settled = close_claims(&pool).await;
    assert!(
        matches!(settled.as_slice(), [ferryx_hub::lanes::settle::Settlement::Objected { reasons }]
            if reasons.iter().any(|reason| reason.contains("uncommitted"))),
        "{settled:?}"
    );
    // The refused claim goes back to the worker with the reason, not to the owner.
    let (state, detail) = goal_state(&pool, &goal).await;
    assert_eq!(state, RunState::Ready, "{detail}");
    assert!(detail.starts_with(SETTLE_REFUSED), "{detail}");
    assert!(latest_instruction(&pool, &goal)
        .await
        .contains("uncommitted"));
    let posted: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM supervisor_app_transcript WHERE text LIKE 'SETTLE_REFUSED%'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        posted, 1,
        "the refusal is posted to the goal's conversation once"
    );
}

/// A verify-time hold that commits inside the verifier's transaction is reported once too: the
/// owner is asked the question the grant withheld, in the same app transcript.
#[tokio::test]
async fn a_goal_the_verifier_holds_for_the_owner_is_reported_once() {
    let pool = owner_pool().await;
    let (goal, lane) = admit(&pool, "m-1", None).await;
    let control = idle_control();
    dispatcher(&pool, control.clone(), PANE).drain().await;
    let _repo = use_clean_repo(&pool, &lane, "NOT READY").await;
    settle(&pool, PANE, 1_000).await;

    let model = ScriptedModel::new(&[ASSESS_PUSH]);
    completion_scheduler(&pool, model, control)
        .tick(epoch())
        .await
        .unwrap();
    let (state, detail) = goal_state(&pool, &goal).await;
    assert_eq!(state, RunState::AwaitingOwner, "{detail}");
    assert!(detail.starts_with(GRANT_EXCEEDED), "{detail}");

    let reports = reports_of(&pool, &goal).await;
    assert_eq!(reports.len(), 1, "{reports:?}");
    assert!(
        reports[0].starts_with("확인 필요: Write result.txt\n"),
        "{reports:?}"
    );
    assert!(reports[0].contains(GRANT_EXCEEDED), "{reports:?}");
}

/// A pause and resume while the run goes bumps the goal revision but asks the worker nothing
/// new: the settled run is still graded and completes the goal.
#[tokio::test]
async fn a_run_that_outlived_a_pause_is_still_graded() {
    let pool = owner_pool().await;
    let (goal, lane) = admit(&pool, "m-1", None).await;
    let control = idle_control();
    dispatcher(&pool, control.clone(), PANE).drain().await;
    let _repo = use_clean_repo(&pool, &lane, "READY").await;
    let running = goal_of(&pool, &goal).await.unwrap().unwrap();
    let paused = transition_goal(
        &pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        &goal,
        running.revision,
        RunState::Running,
        RunState::Paused,
        Some("owner paused"),
    )
    .await
    .unwrap();
    transition_goal(
        &pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        &goal,
        paused.revision,
        RunState::Paused,
        RunState::Running,
        Some("owner resumed"),
    )
    .await
    .unwrap();
    settle(&pool, PANE, 1_000).await;

    let model = ScriptedModel::new(&[ASSESS_COMPLETE, CONVERGED]);
    let resumed = goal_of(&pool, &goal).await.unwrap().unwrap();
    assert!(
        resumed.revision > running.revision,
        "the hold bumped the revision"
    );
    transition_goal(
        &pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        &goal,
        resumed.revision,
        RunState::Running,
        RunState::Verifying,
        None,
    )
    .await
    .unwrap();
    let driver = CompletionDriver::new(
        pool.clone(),
        ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        judge(&pool, model.clone()),
        control,
        HOST,
    );
    let graded = driver.verify(&goal).await.unwrap();
    assert!(matches!(graded, Verification::Claimed { .. }), "{graded:?}");
    close_claims(&pool).await;
    let (state, detail) = goal_state(&pool, &goal).await;
    assert_eq!(state, RunState::Completed, "{detail}");
    assert_eq!(model.prompts().len(), 2, "graded, not redone");
    assert_eq!(turns_used(&pool, &lane).await, 0);
}

/// A verify-time owner hold bumps the revision; the owner's approval releases the goal to
/// `verifying` (T13 `release_target`: the latest run settled) without queueing anything. The
/// settled run still answers what the worker was asked, so it is graded and completes the goal
/// at the approved revision. The approval's write is reproduced here as one row update until
/// T13's `approve` is on this branch; after the rebase this drives `request::handle`.
#[tokio::test]
async fn an_approved_verify_time_hold_grades_the_settled_run() {
    let pool = owner_pool().await;
    let (goal, lane) = admit(&pool, "m-1", None).await;
    let control = idle_control();
    dispatcher(&pool, control.clone(), PANE).drain().await;
    let _repo = use_clean_repo(&pool, &lane, "READY").await;
    settle(&pool, PANE, 1_000).await;
    let running = goal_of(&pool, &goal).await.unwrap().unwrap();
    let verifying = transition_goal(
        &pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        &goal,
        running.revision,
        RunState::Running,
        RunState::Verifying,
        None,
    )
    .await
    .unwrap();
    let held = transition_goal(
        &pool, &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        &goal,
        verifying.revision,
        RunState::Verifying,
        RunState::AwaitingOwner,
        Some("OWNER_APPROVAL_REQUIRED: unproven r1; a supervised goal does not continue without the owner"),
    )
    .await
    .unwrap();
    assert!(
        held.revision > verifying.revision,
        "the hold bumped the revision"
    );
    // The approval: awaiting_owner -> verifying at the hold's revision, nothing queued.
    let approved = sqlx::query(
        "UPDATE supervisor_goals SET run_state = 'verifying', state_detail = 'OWNER_APPROVED: by owner'
          WHERE goal_id = ? AND revision = ? AND run_state = 'awaiting_owner'",
    )
    .bind(&goal)
    .bind(held.revision)
    .execute(&pool)
    .await
    .unwrap();
    assert_eq!(approved.rows_affected(), 1);

    let model = ScriptedModel::new(&[ASSESS_COMPLETE, CONVERGED]);
    let driver = CompletionDriver::new(
        pool.clone(),
        ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        judge(&pool, model.clone()),
        control.clone(),
        HOST,
    );
    let graded = driver.verify(&goal).await.unwrap();
    assert!(
        matches!(graded, Verification::Claimed { .. }),
        "the settled run was not graded: {graded:?}"
    );
    close_claims(&pool).await;
    let (state, detail) = goal_state(&pool, &goal).await;
    assert_eq!(state, RunState::Completed, "{detail}");
    let record: RunEvidence = serde_json::from_str(
        detail
            .strip_prefix(VERIFIED)
            .unwrap()
            .trim_start_matches(": "),
    )
    .unwrap();
    assert_eq!(record.goal_revision, held.revision);
    assert_eq!(record.request_id, sends(&control)[0]);
    assert_eq!(model.prompts().len(), 2, "graded, not redone");
    assert_eq!(sends(&control).len(), 1, "no new run");
    assert_eq!(turns_used(&pool, &lane).await, 0);
}

/// A lane pause that commits while the judge decides: the decision writes nothing.
#[tokio::test]
async fn a_lane_pause_during_grading_writes_nothing() {
    let pool = owner_pool().await;
    let (goal, lane) = admit(&pool, "m-1", None).await;
    let control = idle_control();
    dispatcher(&pool, control.clone(), PANE).drain().await;
    let _repo = use_clean_repo(&pool, &lane, "READY").await;
    settle(&pool, PANE, 1_000).await;
    let running = goal_of(&pool, &goal).await.unwrap().unwrap();
    transition_goal(
        &pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        &goal,
        running.revision,
        RunState::Running,
        RunState::Verifying,
        None,
    )
    .await
    .unwrap();

    let (entered_tx, mut entered) = mpsc::unbounded_channel();
    let gate = Arc::new(Notify::new());
    let model = Arc::new(ScriptedModel::with(
        &[ASSESS_COMPLETE, CONVERGED],
        Some((entered_tx, gate.clone())),
    ));
    let driver = Arc::new(CompletionDriver::new(
        pool.clone(),
        ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        judge(&pool, model),
        control,
        HOST,
    ));
    let grading = {
        let driver = driver.clone();
        let goal = goal.clone();
        tokio::spawn(async move { driver.verify(&goal).await })
    };
    timeout(DEADLINE, entered.recv())
        .await
        .expect("the judge was asked")
        .unwrap();
    assert!(ferryx_hub::lanes::pause::pause(
        &pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        &lane,
        "owner"
    )
    .await
    .unwrap());
    gate.notify_one();
    let result = timeout(DEADLINE, grading).await.unwrap().unwrap().unwrap();
    assert_eq!(
        result,
        Verification::Skipped {
            code: LANE_PAUSED.into()
        }
    );
    assert_eq!(goal_state(&pool, &goal).await.0, RunState::Verifying);
    assert_eq!(
        requirement_status(&pool, &lane).await.0,
        RequirementStatus::Pending
    );
}

/// A lane pause that commits while the judge decides a correction: no corrective run, no
/// counted turn.
#[tokio::test]
async fn a_lane_pause_during_a_correction_decision_writes_nothing() {
    let pool = owner_pool().await;
    let (goal, lane) = admit(&pool, "m-1", None).await;
    let control = idle_control();
    dispatcher(&pool, control.clone(), PANE).drain().await;
    let _repo = use_clean_repo(&pool, &lane, "NOT READY").await;
    settle(&pool, PANE, 1_000).await;
    let running = goal_of(&pool, &goal).await.unwrap().unwrap();
    transition_goal(
        &pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        &goal,
        running.revision,
        RunState::Running,
        RunState::Verifying,
        None,
    )
    .await
    .unwrap();

    let (entered_tx, mut entered) = mpsc::unbounded_channel();
    let gate = Arc::new(Notify::new());
    let model = Arc::new(ScriptedModel::with(
        &[ASSESS_CONTINUE],
        Some((entered_tx, gate.clone())),
    ));
    let driver = Arc::new(CompletionDriver::new(
        pool.clone(),
        ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        judge(&pool, model),
        control.clone(),
        HOST,
    ));
    let grading = {
        let driver = driver.clone();
        let goal = goal.clone();
        tokio::spawn(async move { driver.verify(&goal).await })
    };
    timeout(DEADLINE, entered.recv())
        .await
        .expect("the judge was asked")
        .unwrap();
    assert!(ferryx_hub::lanes::pause::pause(
        &pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        &lane,
        "owner"
    )
    .await
    .unwrap());
    gate.notify_one();
    let result = timeout(DEADLINE, grading).await.unwrap().unwrap().unwrap();
    assert_eq!(
        result,
        Verification::Skipped {
            code: LANE_PAUSED.into()
        }
    );
    assert_eq!(goal_state(&pool, &goal).await.0, RunState::Verifying);
    assert!(
        ready_dispatches(&pool, 10).await.unwrap().is_empty(),
        "no corrective run"
    );
    assert_eq!(turns_used(&pool, &lane).await, 0);
    assert_eq!(sends(&control).len(), 1);
}

/// The binding moved to a new generation while the judge decided: the old run never
/// completes the goal.
#[tokio::test]
async fn a_run_of_an_old_generation_never_completes_the_goal() {
    let pool = owner_pool().await;
    let (goal, lane) = admit(&pool, "m-1", None).await;
    let control = idle_control();
    dispatcher(&pool, control.clone(), PANE).drain().await;
    let _repo = use_clean_repo(&pool, &lane, "READY").await;
    settle(&pool, PANE, 1_000).await;
    let running = goal_of(&pool, &goal).await.unwrap().unwrap();
    transition_goal(
        &pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        &goal,
        running.revision,
        RunState::Running,
        RunState::Verifying,
        None,
    )
    .await
    .unwrap();

    let (entered_tx, mut entered) = mpsc::unbounded_channel();
    let gate = Arc::new(Notify::new());
    let model = Arc::new(ScriptedModel::with(
        &[ASSESS_COMPLETE, CONVERGED],
        Some((entered_tx, gate.clone())),
    ));
    let driver = Arc::new(CompletionDriver::new(
        pool.clone(),
        ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        judge(&pool, model),
        control,
        HOST,
    ));
    let grading = {
        let driver = driver.clone();
        let goal = goal.clone();
        tokio::spawn(async move { driver.verify(&goal).await })
    };
    timeout(DEADLINE, entered.recv())
        .await
        .expect("the judge was asked")
        .unwrap();
    let binding = execution_binding_of(&pool, &goal).await.unwrap().unwrap();
    ferryx_hub::supervisor::advance_generation(&pool, &goal, binding.generation, Some(PANE))
        .await
        .unwrap();
    gate.notify_one();
    let result = timeout(DEADLINE, grading).await.unwrap().unwrap().unwrap();
    assert_eq!(
        result,
        Verification::Skipped {
            code: REVISION_CONFLICT.into()
        }
    );
    assert_eq!(goal_state(&pool, &goal).await.0, RunState::Verifying);
    assert_eq!(
        requirement_status(&pool, &lane).await.0,
        RequirementStatus::Pending
    );
}

/// A requirement whose verifier Ferryx cannot run (prose) is never graded by the model alone:
/// the owner waives it or names a runnable check.
#[tokio::test]
async fn a_requirement_without_a_runnable_check_waits_for_the_owner() {
    let pool = owner_pool().await;
    let (goal, lane) = admit(&pool, "m-1", None).await;
    let control = idle_control();
    dispatcher(&pool, control.clone(), PANE).drain().await;
    let _repo = use_clean_repo(&pool, &lane, "READY").await;
    sqlx::query(
        "UPDATE lane_goal_requirements SET verifier = 'the output looks right' WHERE lane_key = ?",
    )
    .bind(&lane)
    .execute(&pool)
    .await
    .unwrap();
    settle(&pool, PANE, 1_000).await;
    let running = goal_of(&pool, &goal).await.unwrap().unwrap();
    transition_goal(
        &pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        &goal,
        running.revision,
        RunState::Running,
        RunState::Verifying,
        None,
    )
    .await
    .unwrap();
    let model = ScriptedModel::new(&[ASSESS_COMPLETE, CONVERGED]);
    let driver = CompletionDriver::new(
        pool.clone(),
        ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        judge(&pool, model.clone()),
        control,
        HOST,
    );
    let held = driver.verify(&goal).await.unwrap();
    assert!(
        matches!(&held, Verification::Held { state: RunState::AwaitingOwner, detail } if detail.starts_with(VERIFIER_NOT_RUNNABLE)),
        "{held:?}"
    );
    assert!(model.prompts().is_empty());
    assert_eq!(
        requirement_status(&pool, &lane).await.0,
        RequirementStatus::Pending
    );
}

/// A run bound on another host gets no local git or local checks; with requirements to check
/// it is held for the owner, never completed from this hub's checkout.
#[tokio::test]
async fn a_remote_run_is_never_checked_against_the_local_checkout() {
    let pool = owner_pool().await;
    let (goal, lane) = admit(&pool, "m-1", None).await;
    let control = idle_control();
    dispatcher(&pool, control.clone(), PANE).drain().await;
    let _repo = use_clean_repo(&pool, &lane, "READY").await;
    settle(&pool, PANE, 1_000).await;
    let running = goal_of(&pool, &goal).await.unwrap().unwrap();
    transition_goal(
        &pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        &goal,
        running.revision,
        RunState::Running,
        RunState::Verifying,
        None,
    )
    .await
    .unwrap();
    // This driver is on another machine than the binding's host.
    let model = ScriptedModel::new(&[ASSESS_COMPLETE, CONVERGED]);
    let driver = CompletionDriver::new(
        pool.clone(),
        ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        judge(&pool, model.clone()),
        control,
        "hub-other",
    );
    let held = driver.verify(&goal).await.unwrap();
    assert!(
        matches!(&held, Verification::Held { state: RunState::AwaitingOwner, detail } if detail.starts_with(REMOTE_CHECK_UNAVAILABLE)),
        "{held:?}"
    );
    assert!(
        model.prompts().is_empty(),
        "nothing graded from the wrong checkout"
    );
    let bundle = ferryx_hub::goals::evidence::collect_for_run(
        &pool,
        &RecordingControl::default(),
        &lane,
        Some(HOST),
        Some(PANE.into()),
        &contract_of(&pool, &lane)
            .await
            .unwrap()
            .unwrap()
            .requirements,
    )
    .await
    .unwrap();
    // With no paired-host transport nothing passes: git is unknown and each check fails with
    // the transport's typed refusal.
    assert!(
        bundle
            .items
            .iter()
            .filter(|item| item.reference.starts_with("git:") || item.reference.starts_with("sig:"))
            .all(|item| item.passed != Some(true)),
        "{:?}",
        bundle.refs()
    );
    assert!(
        bundle.refs().contains(&"git:unknown".to_owned()),
        "{:?}",
        bundle.refs()
    );
    assert!(
        bundle
            .items
            .iter()
            .any(|item| item.reference == "sig:req:r1"
                && item.passed == Some(false)
                && item
                    .detail
                    .contains(ferryx_hub::agent_control::PAIRED_HOST_CAPABILITY_UNAVAILABLE)),
        "{:?}",
        bundle.items
    );
}

/// A run on a paired host is checked on that host: its git state and the requirement's
/// verifier, unchanged from the admitted revision there, run through the paired transport,
/// and the run is graded on those results.
#[tokio::test]
async fn a_paired_host_run_is_checked_on_its_host_and_graded() {
    use ferryx_hub::paired_lane::{fake::FakeHost, scoped};
    const TREE: &str = "/srv/ferryx/.ferryx-worktrees/ws/lane-1";
    let pool = owner_pool().await;
    let (goal, lane) = admit(&pool, "m-1", None).await;
    let control = idle_control();
    dispatcher(&pool, control.clone(), PANE).drain().await;
    sqlx::query("UPDATE lanes SET cwd = ? WHERE key = ?")
        .bind(TREE)
        .bind(&lane)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO lane_owned_worktrees(lane_key, path, state, repo, branch, start_commit, origin_cwd, host_id)
         VALUES (?, ?, 'registered', '/srv/ferryx', 'ferryx/ws/lane-1', 'abc123', '/srv/ferryx', ?)",
    )
    .bind(&lane)
    .bind(TREE)
    .bind(HOST)
    .execute(&pool)
    .await
    .unwrap();
    settle(&pool, PANE, 1_000).await;
    let running = goal_of(&pool, &goal).await.unwrap().unwrap();
    transition_goal(
        &pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        &goal,
        running.revision,
        RunState::Running,
        RunState::Verifying,
        None,
    )
    .await
    .unwrap();
    let host = Arc::new(FakeHost::default());
    host.answer("git status --porcelain --untracked-files=no", 0, "");
    host.answer("git rev-parse --verify -q HEAD", 0, "def456\n");
    host.answer("git rev-list --count HEAD --not --remotes", 0, "0\n");
    host.answer(
        "git --no-replace-objects cat-file -e abc123:./verify.sh",
        0,
        "",
    );
    host.answer(
        "git --no-replace-objects diff --quiet --no-ext-diff --no-textconv abc123 -- verify.sh",
        0,
        "",
    );
    host.answer("sh verify.sh", 0, "READY");
    let model = ScriptedModel::new(&[ASSESS_COMPLETE, CONVERGED]);
    // This driver is on another machine than the binding's host.
    let driver = CompletionDriver::new(
        pool.clone(),
        ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        judge(&pool, model.clone()),
        control,
        "hub-other",
    );
    let graded = scoped(host.clone(), driver.verify(&goal)).await.unwrap();
    assert!(matches!(graded, Verification::Claimed { .. }), "{graded:?}");
    assert_eq!(model.prompts().len(), 2, "graded on the host's checks");
    let calls = host.calls();
    assert!(
        calls.contains(&format!("run {HOST} {TREE} sh verify.sh 120s")),
        "{calls:?}"
    );
    assert!(
        calls.iter().all(|call| call.contains(TREE)),
        "nothing ran outside the worktree: {calls:?}"
    );

    // A verifier the worker changed on the host is not run as it was left.
    host.answer(
        "git --no-replace-objects diff --quiet --no-ext-diff --no-textconv abc123 -- verify.sh",
        1,
        "",
    );
    let requirements = contract_of(&pool, &lane)
        .await
        .unwrap()
        .unwrap()
        .requirements;
    let unpinned = scoped(
        host,
        ferryx_hub::goals::evidence::unpinned_verifiers(&pool, &lane, Some(HOST), &requirements),
    )
    .await
    .unwrap();
    assert!(unpinned[0].starts_with(VERIFIER_UNPINNED), "{unpinned:?}");
}

/// A settle whose pane is not idle when it is about to be graded (a quiet-timer idle) is not
/// graded; the judge is never asked.
#[tokio::test]
async fn an_early_settle_on_a_busy_pane_is_not_graded() {
    let pool = owner_pool().await;
    let (goal, lane) = admit(&pool, "m-1", None).await;
    let control = idle_control();
    dispatcher(&pool, control.clone(), PANE).drain().await;
    let _repo = use_clean_repo(&pool, &lane, "READY").await;
    settle(&pool, PANE, 1_000).await;
    let running = goal_of(&pool, &goal).await.unwrap().unwrap();
    transition_goal(
        &pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        &goal,
        running.revision,
        RunState::Running,
        RunState::Verifying,
        None,
    )
    .await
    .unwrap();
    *control.result.lock().unwrap() = json!({"session": {"state": "working"}});
    let model = ScriptedModel::new(&[]);
    let driver = CompletionDriver::new(
        pool.clone(),
        ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        judge(&pool, model.clone()),
        control,
        HOST,
    );
    assert_eq!(
        driver.verify(&goal).await.unwrap(),
        Verification::Skipped {
            code: PANE_NOT_IDLE.into()
        }
    );
    assert!(model.prompts().is_empty());
    assert_eq!(goal_state(&pool, &goal).await.0, RunState::Verifying);
}

/// Sets the bound pane's screen to `text`, idle and with no pending prompt.
pub(super) fn show_screen(control: &RecordingControl, text: &str) {
    *control.result.lock().unwrap() = json!({
        "session": {
            "state": "idle",
            "stateSource": "provider",
            "tier": "provider",
            "pending": null,
            "screen": {"revision": "r2", "text": text}
        }
    });
}

/// The worker's typed `lane_ask` during its run, as its own bound session.
pub(super) async fn worker_asks(pool: &SqlitePool, lane: &str, question: &str) {
    let reporter = ferryx_hub::lanes::evidence::Reporter {
        host_id: HOST.into(),
        session_id: PANE.into(),
    };
    ferryx_hub::lanes::ask::ask(
        pool,
        &reporter,
        &ferryx_hub::lanes::evidence::GitRemote,
        lane,
        question,
        chrono::Utc::now().timestamp_millis() + 1,
    )
    .await
    .unwrap();
}

/// A worker that asked the owner a question through the typed `lane_ask`: the run is not
/// graded (the judge is never asked), the goal waits for the owner with the question, and the
/// question reaches the goal's origin in one report. A retried wake and a repeated settle hook
/// for the same revision post nothing more.
#[tokio::test]
async fn a_blocked_worker_waits_for_the_owner_and_is_reported_once() {
    let pool = owner_pool().await;
    let (goal, lane) = admit(&pool, "m-1", None).await;
    let control = idle_control();
    dispatcher(&pool, control.clone(), PANE).drain().await;
    let _repo = use_clean_repo(&pool, &lane, "READY").await;
    worker_asks(&pool, &lane, "Which staging token should the verifier use?").await;
    settle_quietly(&pool, PANE, 1_000).await;

    let model = ScriptedModel::new(&[ASSESS_COMPLETE, CONVERGED]);
    let scheduler = completion_scheduler(&pool, model.clone(), control.clone());
    scheduler.tick(epoch()).await.unwrap();
    let (state, detail) = goal_state(&pool, &goal).await;
    assert_eq!(state, RunState::AwaitingOwner, "{detail}");
    assert_eq!(
        detail,
        format!("{WORKER_BLOCKED}: Which staging token should the verifier use?")
    );
    assert!(model.prompts().is_empty(), "a blocked run is never graded");
    assert_eq!(
        requirement_status(&pool, &lane).await.0,
        RequirementStatus::Pending
    );
    assert_eq!(turns_used(&pool, &lane).await, 0, "no corrective run");
    assert!(ready_dispatches(&pool, 10).await.unwrap().is_empty());

    let reports = reports_of(&pool, &goal).await;
    assert_eq!(reports.len(), 1, "{reports:?}");
    assert!(
        reports[0].starts_with("확인 필요: Write result.txt\n"),
        "{reports:?}"
    );
    assert!(
        reports[0].contains("Which staging token should the verifier use?"),
        "{reports:?}"
    );

    // A retried wake, a second verification pass and the settle hook again: nothing new.
    let later = epoch() + chrono::Duration::minutes(5);
    scheduler.tick(later).await.unwrap();
    let driver = CompletionDriver::new(
        pool.clone(),
        ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        judge(&pool, model.clone()),
        control,
        HOST,
    );
    assert!(matches!(
        driver.verify(&goal).await.unwrap(),
        Verification::Skipped { .. }
    ));
    ferryx_hub::supervisor::after_settle(
        &pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        &goal,
        RunState::AwaitingOwner,
    )
    .await;
    assert_eq!(
        reports_of(&pool, &goal).await,
        reports,
        "asked once per revision"
    );
    let transcript_rows: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM supervisor_app_transcript WHERE request_id LIKE 'goal-report:%'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(transcript_rows, 1);
    assert!(model.prompts().is_empty());
    assert_eq!(goal_state(&pool, &goal).await.0, RunState::AwaitingOwner);
}

/// The measured agent screens (`crates/ferryx-agent-detect/src/fixtures/screens`): each ends in its
/// agent's chrome (turn summary, composer, footer). With the anchor line their last reply ends
/// on, and the prefixes of a new reply line and of its continuation rows.
const AGENT_SCREENS: [(&str, &str, &str, &str, &str); 7] = [
    (
        "claude/done",
        include_str!("../../../../crates/ferryx-agent-detect/src/fixtures/screens/claude/done.screen"),
        "It doesn't affect this ls command.",
        "⏺ ",
        "  ",
    ),
    (
        "claude/after-turn-idle",
        include_str!(
            "../../../../crates/ferryx-agent-detect/src/fixtures/screens/claude/after-turn-idle.screen"
        ),
        "plain ls.",
        "⏺ ",
        "  ",
    ),
    (
        "codex/done",
        include_str!("../../../../crates/ferryx-agent-detect/src/fixtures/screens/codex/done.screen"),
        "Command completed successfully.",
        "• ",
        "  ",
    ),
    (
        "pi/done",
        include_str!("../../../../crates/ferryx-agent-detect/src/fixtures/screens/pi/done.screen"),
        "now exists as an empty file",
        " ",
        " ",
    ),
    (
        "claude/resumed",
        include_str!("../../../../crates/ferryx-agent-detect/src/fixtures/screens/claude/resumed.screen"),
        "contains the current date",
        "⏺ ",
        "  ",
    ),
    (
        "pi/resumed",
        include_str!("../../../../crates/ferryx-agent-detect/src/fixtures/screens/pi/resumed.screen"),
        "now exists as an empty file",
        " ",
        " ",
    ),
    (
        "omp/idle-after-turn",
        include_str!(
            "../../../../crates/ferryx-agent-detect/src/fixtures/screens/omp/idle-after-turn.screen"
        ),
        "Done. The command ran.",
        " ",
        " ",
    ),
];

/// `screen` with `rows` inserted after the last line containing `anchor`.
fn insert_after(screen: &str, anchor: &str, rows: &[String]) -> String {
    let mut lines: Vec<String> = screen.lines().map(str::to_owned).collect();
    let at = lines
        .iter()
        .rposition(|line| line.contains(anchor))
        .unwrap_or_else(|| panic!("no line contains {anchor:?}"))
        + 1;
    for (offset, row) in rows.iter().enumerate() {
        lines.insert(at + offset, row.clone());
    }
    lines.join("\n")
}

/// Runs one admitted goal to its settle with `screen` on the bound pane, grades it with a model
/// that would complete it, and returns (goal id, its state and detail, judge prompts).
async fn settle_with_screen(screen: &str) -> (SqlitePool, String, RunState, String, usize) {
    let pool = owner_pool().await;
    let (goal, lane) = admit(&pool, "m-1", None).await;
    let control = idle_control();
    dispatcher(&pool, control.clone(), PANE).drain().await;
    let repo = use_clean_repo(&pool, &lane, "READY").await;
    show_screen(&control, screen);
    settle(&pool, PANE, 1_000).await;
    let model = ScriptedModel::new(&[ASSESS_COMPLETE, CONVERGED]);
    completion_scheduler(&pool, model.clone(), control)
        .tick(epoch())
        .await
        .unwrap();
    close_claims(&pool).await;
    drop(repo);
    let (state, detail) = goal_state(&pool, &goal).await;
    let prompts = model.prompts().len();
    (pool, goal, state, detail, prompts)
}

/// Screen text is never evidence and never asks: a `BLOCKED:` reply above each real agent
/// screen's chrome holds nothing. The run is graded and completes like any other.
#[tokio::test]
async fn a_blocked_line_on_each_agents_screen_never_holds_the_goal() {
    let question = "Which staging token should the verifier use?";
    for (name, screen, anchor, prefix, _) in AGENT_SCREENS {
        let screen = insert_after(
            screen,
            anchor,
            &[String::new(), format!("{prefix}BLOCKED: {question}")],
        );
        let (_, _, state, detail, prompts) = settle_with_screen(&screen).await;
        assert_eq!(state, RunState::Completed, "{name}: {detail}");
        assert!(!detail.starts_with(WORKER_BLOCKED), "{name}: {detail}");
        assert_eq!(prompts, 2, "{name}: graded");
    }
}

/// A question the worker asked during an earlier run is not this run's question.
#[tokio::test]
async fn an_ask_from_before_the_run_does_not_hold_it() {
    let pool = owner_pool().await;
    let (goal, lane) = admit(&pool, "m-1", None).await;
    let control = idle_control();
    dispatcher(&pool, control.clone(), PANE).drain().await;
    let _repo = use_clean_repo(&pool, &lane, "READY").await;
    let reporter = ferryx_hub::lanes::evidence::Reporter {
        host_id: HOST.into(),
        session_id: PANE.into(),
    };
    ferryx_hub::lanes::ask::ask(
        &pool,
        &reporter,
        &ferryx_hub::lanes::evidence::GitRemote,
        &lane,
        "An old question?",
        1,
    )
    .await
    .unwrap();
    settle(&pool, PANE, 1_000).await;
    let model = ScriptedModel::new(&[ASSESS_COMPLETE, CONVERGED]);
    completion_scheduler(&pool, model.clone(), control)
        .tick(epoch())
        .await
        .unwrap();
    // The old question does not hold the grading: it converges on a done claim.
    let (state, detail) = goal_state(&pool, &goal).await;
    assert_eq!(state, RunState::Verifying, "{detail}");
    assert!(detail.starts_with(SETTLE_PENDING), "{detail}");
    let settled = close_claims(&pool).await;
    assert!(
        settled.iter().all(|settlement| settlement.passed()),
        "{settled:?}"
    );
    let (state, detail) = goal_state(&pool, &goal).await;
    assert_eq!(state, RunState::Completed, "{detail}");
}

/// On the same chrome, a mention (`NOT BLOCKED: fine`), a template answer (`BLOCKED: none`, a bare
/// `BLOCKED:`) and the echoed instruction wrapped so a row starts with `BLOCKED:` are ordinary
/// output: the run is graded and completes.
#[tokio::test]
async fn a_mention_or_the_echoed_contract_on_agent_chrome_is_graded_normally() {
    let mut screens = Vec::new();
    for (name, screen, anchor, prefix, _) in AGENT_SCREENS {
        screens.push((
            format!("{name} + NOT BLOCKED"),
            insert_after(
                screen,
                anchor,
                &[String::new(), format!("{prefix}NOT BLOCKED: fine")],
            ),
        ));
    }
    for (name, screen, anchor, prefix, _) in &AGENT_SCREENS[..2] {
        for answer in ["BLOCKED: none", "BLOCKED: N/A.", "BLOCKED:"] {
            screens.push((
                format!("{name} + {answer}"),
                insert_after(
                    screen,
                    anchor,
                    &[String::new(), format!("{prefix}{answer}")],
                ),
            ));
        }
    }
    let (_, claude_done, _, _, _) = AGENT_SCREENS[0];
    let echoed = insert_after(
        claude_done,
        "run the shell command: ls -la",
        &[
            "  Create result.txt containing READY. When you finish, end with a summary of at most three sentences. If you".to_owned(),
            "  need the owner, write one line starting with `".to_owned(),
            "  BLOCKED:` followed by the question, then stop. After you finish, stay idle: do not poll or start other work.".to_owned(),
        ],
    );
    screens.push(("claude/done + wrapped echoed instruction".into(), echoed));
    let bare = insert_after(
        claude_done,
        "It doesn't affect this ls command.",
        &["BLOCKED:` followed by the question, then stop. After you finish, stay idle: do not poll or start other work.".to_owned()],
    );
    screens.push(("claude/done + contract row above the chrome".into(), bare));
    for (name, screen) in screens {
        let (_, _, state, detail, prompts) = settle_with_screen(&screen).await;
        assert_eq!(state, RunState::Completed, "{name}: {detail}");
        assert!(detail.starts_with(VERIFIED), "{name}: {detail}");
        assert_eq!(prompts, 2, "{name}: graded");
    }
}

/// A judge failure keeps the goal verifying with a visible reason and backs off: the next
/// pass does not ask the judge again before the retry is due.
#[tokio::test]
async fn a_judge_failure_backs_off_instead_of_retrying_every_tick() {
    let pool = owner_pool().await;
    let (goal, lane) = admit(&pool, "m-1", None).await;
    let control = idle_control();
    dispatcher(&pool, control.clone(), PANE).drain().await;
    let _repo = use_clean_repo(&pool, &lane, "READY").await;
    settle(&pool, PANE, 1_000).await;
    let running = goal_of(&pool, &goal).await.unwrap().unwrap();
    transition_goal(
        &pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        &goal,
        running.revision,
        RunState::Running,
        RunState::Verifying,
        None,
    )
    .await
    .unwrap();
    // No scripted answers: every judge turn fails, twice per assessment (one retry).
    let model = ScriptedModel::new(&[]);
    let driver = CompletionDriver::new(
        pool.clone(),
        ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        judge(&pool, model.clone()),
        control,
        HOST,
    );
    assert_eq!(
        driver.verify(&goal).await.unwrap(),
        Verification::Skipped {
            code: JUDGE_UNAVAILABLE.into()
        }
    );
    let asked = model.prompts().len();
    assert!(asked >= 1);
    let (state, detail) = goal_state(&pool, &goal).await;
    assert_eq!(state, RunState::Verifying);
    assert!(detail.starts_with(JUDGE_UNAVAILABLE), "{detail}");
    assert_eq!(
        driver.verify(&goal).await.unwrap(),
        Verification::Skipped {
            code: RETRY_NOT_DUE.into()
        }
    );
    assert_eq!(
        model.prompts().len(),
        asked,
        "no judge call before the retry is due"
    );
}

/// A goal whose settled run waits to be graded, its pane idle and its report filed. Keep the
/// returned guard alive for the test.
async fn verifying_goal() -> (SqlitePool, String, Arc<RecordingControl>, TempRepo) {
    let pool = owner_pool().await;
    let (goal, lane) = admit(&pool, "m-1", None).await;
    let control = idle_control();
    dispatcher(&pool, control.clone(), PANE).drain().await;
    let repo = use_clean_repo(&pool, &lane, "READY").await;
    settle(&pool, PANE, 1_000).await;
    let running = goal_of(&pool, &goal).await.unwrap().unwrap();
    transition_goal(
        &pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        &goal,
        running.revision,
        RunState::Running,
        RunState::Verifying,
        None,
    )
    .await
    .unwrap();
    (pool, goal, control, repo)
}

/// `(failures, retry_at_ms, first_failed_at_ms, alerted_at_ms)` of the goal's judge streak.
async fn judge_streak(
    pool: &SqlitePool,
    goal: &str,
) -> (i64, Option<i64>, Option<i64>, Option<i64>) {
    sqlx::query_as(
        "SELECT verify_judge_failures, verify_judge_retry_at_ms, verify_judge_first_failed_at_ms,
                verify_judge_alerted_at_ms
           FROM supervisor_goals WHERE goal_id = ?",
    )
    .bind(goal)
    .fetch_one(pool)
    .await
    .unwrap()
}

/// The persisted retry time has passed, as it would once the backoff ran out.
async fn retry_due_now(pool: &SqlitePool, goal: &str) {
    sqlx::query("UPDATE supervisor_goals SET verify_judge_retry_at_ms = 0 WHERE goal_id = ?")
        .bind(goal)
        .execute(pool)
        .await
        .unwrap();
}

/// `(request id, text)` of every judge-health line the goal's conversation (here the app
/// transcript) holds, oldest first.
async fn judge_lines(pool: &SqlitePool) -> Vec<(String, String)> {
    sqlx::query_as(
        "SELECT request_id, text FROM supervisor_app_transcript
          WHERE request_id LIKE 'goal-judge-%' ORDER BY id",
    )
    .fetch_all(pool)
    .await
    .unwrap()
}

/// One grading by a freshly built driver (a restarted hub has nothing in memory).
async fn grade(
    pool: &SqlitePool,
    goal: &str,
    model: &Arc<ScriptedModel>,
    control: &Arc<RecordingControl>,
) -> Verification {
    CompletionDriver::new(
        pool.clone(),
        ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        judge(pool, model.clone()),
        control.clone(),
        HOST,
    )
    .verify(goal)
    .await
    .unwrap()
}

fn skip(code: &str) -> Verification {
    Verification::Skipped { code: code.into() }
}

/// The backoff is on the goal row: a driver built after the failure (a restarted hub) still
/// waits for it and asks the judge nothing.
#[tokio::test]
async fn a_judge_backoff_survives_a_new_driver() {
    let (pool, goal, control, _repo) = verifying_goal().await;
    let failing = ScriptedModel::new(&[]);
    assert_eq!(
        grade(&pool, &goal, &failing, &control).await,
        skip(JUDGE_UNAVAILABLE)
    );
    let (failures, retry_at, first, alerted) = judge_streak(&pool, &goal).await;
    assert_eq!((failures, alerted), (1, None));
    let first = first.expect("the streak's start is recorded");
    assert_eq!(retry_at, Some(first + JUDGE_RETRY.as_millis() as i64));

    let fresh = ScriptedModel::new(&[ASSESS_COMPLETE, CONVERGED]);
    assert_eq!(
        grade(&pool, &goal, &fresh, &control).await,
        skip(RETRY_NOT_DUE)
    );
    assert!(
        fresh.prompts().is_empty(),
        "no judge call before the retry is due"
    );
}

/// An assessment that answers does not end the streak when the blind convergence check then
/// fails: the count accumulates and the delay doubles. The grading that answers in full clears
/// all four columns.
#[tokio::test]
async fn a_failing_convergence_after_an_answered_assessment_keeps_counting() {
    let (pool, goal, control, _repo) = verifying_goal().await;
    for round in 1..=3_i64 {
        retry_due_now(&pool, &goal).await;
        let model = ScriptedModel::new(&[ASSESS_COMPLETE]);
        let before = ferryx_hub::supervisor::transcript::now_ms();
        assert_eq!(
            grade(&pool, &goal, &model, &control).await,
            skip(JUDGE_UNAVAILABLE)
        );
        let after = ferryx_hub::supervisor::transcript::now_ms();
        assert_eq!(
            model.prompts().len(),
            2,
            "the assessment answered, the convergence check failed"
        );
        let (failures, retry_at, _, _) = judge_streak(&pool, &goal).await;
        assert_eq!(failures, round);
        let delay = (JUDGE_RETRY.as_millis() as i64) << (round - 1);
        let retry_at = retry_at.unwrap();
        assert!(
            retry_at - after <= delay && delay <= retry_at - before,
            "round {round}: the retry waits {delay} ms"
        );
    }

    retry_due_now(&pool, &goal).await;
    let model = ScriptedModel::new(&[ASSESS_COMPLETE, CONVERGED]);
    let graded = grade(&pool, &goal, &model, &control).await;
    assert!(matches!(graded, Verification::Claimed { .. }), "{graded:?}");
    assert_eq!(judge_streak(&pool, &goal).await, (0, None, None, None));
    assert!(
        judge_lines(&pool).await.is_empty(),
        "no alert went out, so no recovery either"
    );
}

/// The goal's conversation hears nothing before the threshold, one line at the fifth failure,
/// nothing more after a restart, and one recovery line when grading answers again. The goal
/// stays verifying throughout.
#[tokio::test]
async fn the_owner_hears_a_failing_grading_once_and_its_recovery_once() {
    let (pool, goal, control, _repo) = verifying_goal().await;
    let failing = ScriptedModel::new(&[]);
    for failure in 1..JUDGE_ALERT_FAILURES {
        retry_due_now(&pool, &goal).await;
        assert_eq!(
            grade(&pool, &goal, &failing, &control).await,
            skip(JUDGE_UNAVAILABLE)
        );
        assert!(
            judge_lines(&pool).await.is_empty(),
            "no alert after {failure} failures"
        );
    }
    retry_due_now(&pool, &goal).await;
    assert_eq!(
        grade(&pool, &goal, &failing, &control).await,
        skip(JUDGE_UNAVAILABLE)
    );
    let (failures, _, first, alerted) = judge_streak(&pool, &goal).await;
    let first = first.unwrap();
    assert_eq!(failures, JUDGE_ALERT_FAILURES);
    assert!(alerted.is_some());
    let lines = judge_lines(&pool).await;
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert_eq!(lines[0].0, judge_failing_key(&goal, first));
    assert_eq!(goal_state(&pool, &goal).await.0, RunState::Verifying);

    // A restarted hub fails again on the same streak: the line is not repeated.
    retry_due_now(&pool, &goal).await;
    assert_eq!(
        grade(&pool, &goal, &failing, &control).await,
        skip(JUDGE_UNAVAILABLE)
    );
    assert_eq!(judge_lines(&pool).await.len(), 1);
    assert_eq!(goal_state(&pool, &goal).await.0, RunState::Verifying);

    retry_due_now(&pool, &goal).await;
    let model = ScriptedModel::new(&[ASSESS_COMPLETE, CONVERGED]);
    let graded = grade(&pool, &goal, &model, &control).await;
    assert!(matches!(graded, Verification::Claimed { .. }), "{graded:?}");
    let lines = judge_lines(&pool).await;
    assert_eq!(lines.len(), 2, "{lines:?}");
    assert_eq!(lines[1].0, judge_recovered_key(&goal, first));
    assert_eq!(judge_streak(&pool, &goal).await, (0, None, None, None));
}

/// Fifteen minutes after a streak began, the owner hears about it however few failures it
/// had.
#[tokio::test]
async fn a_grading_failing_for_fifteen_minutes_alerts_before_five_failures() {
    let (pool, goal, control, _repo) = verifying_goal().await;
    let failing = ScriptedModel::new(&[]);
    assert_eq!(
        grade(&pool, &goal, &failing, &control).await,
        skip(JUDGE_UNAVAILABLE)
    );
    assert!(judge_lines(&pool).await.is_empty());
    let began = ferryx_hub::supervisor::transcript::now_ms()
        - JUDGE_ALERT_AFTER.as_millis() as i64
        - 60_000;
    sqlx::query(
        "UPDATE supervisor_goals
            SET verify_judge_first_failed_at_ms = ?, verify_judge_retry_at_ms = 0
          WHERE goal_id = ?",
    )
    .bind(began)
    .bind(&goal)
    .execute(&pool)
    .await
    .unwrap();

    assert_eq!(
        grade(&pool, &goal, &failing, &control).await,
        skip(JUDGE_UNAVAILABLE)
    );
    let (failures, _, first, alerted) = judge_streak(&pool, &goal).await;
    assert_eq!((failures, first), (2, Some(began)));
    assert!(alerted.is_some());
    let lines = judge_lines(&pool).await;
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert_eq!(lines[0].0, judge_failing_key(&goal, began));
}

/// A judge turn the owner (or the hub) cancelled.
struct CancelledModel;

#[async_trait]
impl ModelTurn for CancelledModel {
    async fn complete(&self, _prompt: &str) -> Result<String> {
        Err(HubError::message("cancelled"))
    }

    async fn complete_typed(
        &self,
        _prompt: &str,
        _context: ferryx_hub::supervisor::fault::TurnContext,
        _deadline: Option<std::time::Duration>,
    ) -> std::result::Result<String, ferryx_hub::supervisor::fault::TurnFault> {
        Err(ferryx_hub::supervisor::fault::TurnFault::Supervisor(
            ferryx_hub::supervisor::fault::SupervisorFault::Cancelled,
        ))
    }
}

/// An owner cancellation is not a judge failure: it neither starts, counts nor ends a streak,
/// and leaves the visible reason alone.
#[tokio::test]
async fn an_owner_cancellation_is_not_a_judge_failure() {
    let (pool, goal, control, _repo) = verifying_goal().await;
    let cancelled = || {
        let judge = Judge::bare()
            .with_pool(pool.clone())
            .with_fallback(Arc::new(CancelledModel));
        CompletionDriver::new(
            pool.clone(),
            ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
            Arc::new(judge),
            control.clone(),
            HOST,
        )
    };
    let before = goal_state(&pool, &goal).await;
    assert_eq!(
        cancelled().verify(&goal).await.unwrap(),
        skip(JUDGE_CANCELLED)
    );
    assert_eq!(judge_streak(&pool, &goal).await, (0, None, None, None));
    assert_eq!(goal_state(&pool, &goal).await, before);

    let failing = ScriptedModel::new(&[]);
    assert_eq!(
        grade(&pool, &goal, &failing, &control).await,
        skip(JUDGE_UNAVAILABLE)
    );
    retry_due_now(&pool, &goal).await;
    let streak = judge_streak(&pool, &goal).await;
    assert_eq!(
        cancelled().verify(&goal).await.unwrap(),
        skip(JUDGE_CANCELLED)
    );
    assert_eq!(
        judge_streak(&pool, &goal).await,
        streak,
        "neither counted nor reset"
    );
    assert!(judge_lines(&pool).await.is_empty());
}

/// Fails the goal's gradings until its conversation was told the grading keeps failing.
async fn announced_streak(pool: &SqlitePool, goal: &str, control: &Arc<RecordingControl>) -> i64 {
    let failing = ScriptedModel::new(&[]);
    for _ in 0..JUDGE_ALERT_FAILURES {
        retry_due_now(pool, goal).await;
        assert_eq!(
            grade(pool, goal, &failing, control).await,
            skip(JUDGE_UNAVAILABLE)
        );
    }
    let (_, _, first, alerted) = judge_streak(pool, goal).await;
    assert!(alerted.is_some(), "the streak was announced");
    first.unwrap()
}

/// A streak belongs to one revision in `verifying`: an owner correction, or the goal leaving
/// `verifying`, clears it, so the next run neither waits out the old retry time, starts from the
/// old count nor is kept silent by the old alert.
#[tokio::test]
async fn an_owner_correction_or_leaving_verifying_ends_a_judge_streak() {
    let (pool, goal, control, _repo) = verifying_goal().await;
    announced_streak(&pool, &goal, &control).await;
    let verifying = goal_of(&pool, &goal).await.unwrap().unwrap();
    revise_goal(
        &pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        &goal,
        verifying.revision,
    )
    .await
    .unwrap();
    assert_eq!(
        judge_streak(&pool, &goal).await,
        (0, None, None, None),
        "an owner correction"
    );

    let failing = ScriptedModel::new(&[]);
    assert_eq!(
        grade(&pool, &goal, &failing, &control).await,
        skip(JUDGE_UNAVAILABLE)
    );
    assert!(
        !failing.prompts().is_empty(),
        "the old retry time is not waited out"
    );
    let (failures, _, _, alerted) = judge_streak(&pool, &goal).await;
    assert_eq!(
        (failures, alerted),
        (1, None),
        "a fresh streak, not yet announced"
    );

    sqlx::query("UPDATE supervisor_goals SET run_state = 'awaiting_owner' WHERE goal_id = ?")
        .bind(&goal)
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(
        judge_streak(&pool, &goal).await,
        (0, None, None, None),
        "leaving verifying"
    );
}

/// A recovery line that cannot be sent never undoes the grading: the streak is cleared and
/// the verdict applied, and no paid regrading follows.
#[tokio::test]
async fn a_recovery_line_that_cannot_be_sent_keeps_the_grading() {
    let (pool, goal, control, _repo) = verifying_goal().await;
    announced_streak(&pool, &goal, &control).await;
    sqlx::query(
        "CREATE TRIGGER test_refuse_recovered_line BEFORE INSERT ON supervisor_app_transcript
         WHEN NEW.request_id LIKE 'goal-judge-recovered:%'
         BEGIN SELECT RAISE(ABORT, 'the line cannot be sent'); END",
    )
    .execute(&pool)
    .await
    .unwrap();
    retry_due_now(&pool, &goal).await;
    let model = ScriptedModel::new(&[ASSESS_COMPLETE, CONVERGED]);
    let graded = grade(&pool, &goal, &model, &control).await;
    assert!(matches!(graded, Verification::Claimed { .. }), "{graded:?}");
    assert_eq!(judge_streak(&pool, &goal).await, (0, None, None, None));
    assert_eq!(
        judge_lines(&pool).await.len(),
        1,
        "only the failing line went out"
    );
}

/// A judge call whose task was lost (not the hub's cancellation) is a failure that backs off.
struct LostTaskModel;

#[async_trait]
impl ModelTurn for LostTaskModel {
    async fn complete(&self, _prompt: &str) -> Result<String> {
        Err(HubError::message("lost"))
    }

    async fn complete_typed(
        &self,
        _prompt: &str,
        _context: ferryx_hub::supervisor::fault::TurnContext,
        _deadline: Option<std::time::Duration>,
    ) -> std::result::Result<String, ferryx_hub::supervisor::fault::TurnFault> {
        Err(ferryx_hub::supervisor::fault::TurnFault::Supervisor(
            ferryx_hub::supervisor::fault::SupervisorFault::task_lost("the turn's task ended"),
        ))
    }
}

#[tokio::test]
async fn a_lost_judge_task_backs_off_like_a_failure() {
    let (pool, goal, control, _repo) = verifying_goal().await;
    let judge = Judge::bare()
        .with_pool(pool.clone())
        .with_fallback(Arc::new(LostTaskModel));
    let driver = CompletionDriver::new(
        pool.clone(),
        ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        Arc::new(judge),
        control.clone(),
        HOST,
    );
    assert_eq!(
        driver.verify(&goal).await.unwrap(),
        skip(SUPERVISOR_DEGRADED)
    );
    let (failures, retry_at, _, _) = judge_streak(&pool, &goal).await;
    assert_eq!(failures, 1);
    assert!(retry_at.is_some());
    assert_eq!(driver.verify(&goal).await.unwrap(), skip(RETRY_NOT_DUE));
}

/// A retry time further ahead than the longest backoff was written before the wall clock was
/// set back: it is due, so the goal does not stall for the size of the skew.
#[tokio::test]
async fn a_retry_time_beyond_the_longest_backoff_is_due() {
    let (pool, goal, control, _repo) = verifying_goal().await;
    let failing = ScriptedModel::new(&[]);
    assert_eq!(
        grade(&pool, &goal, &failing, &control).await,
        skip(JUDGE_UNAVAILABLE)
    );
    let ahead = ferryx_hub::supervisor::transcript::now_ms() + 2 * 60 * 60 * 1000;
    sqlx::query("UPDATE supervisor_goals SET verify_judge_retry_at_ms = ? WHERE goal_id = ?")
        .bind(ahead)
        .bind(&goal)
        .execute(&pool)
        .await
        .unwrap();
    let again = ScriptedModel::new(&[]);
    assert_eq!(
        grade(&pool, &goal, &again, &control).await,
        skip(JUDGE_UNAVAILABLE)
    );
    assert!(!again.prompts().is_empty(), "the judge was asked");
    assert_eq!(judge_streak(&pool, &goal).await.0, 2);
}

/// The fifteen-minute rule needs no further failure: an offer of the goal while its backoff
/// still runs announces a streak that began fifteen minutes ago, once, and asks no judge.
#[tokio::test]
async fn a_streak_fifteen_minutes_old_is_announced_without_another_failure() {
    let (pool, goal, control, _repo) = verifying_goal().await;
    let failing = ScriptedModel::new(&[]);
    assert_eq!(
        grade(&pool, &goal, &failing, &control).await,
        skip(JUDGE_UNAVAILABLE)
    );
    let began = ferryx_hub::supervisor::transcript::now_ms()
        - JUDGE_ALERT_AFTER.as_millis() as i64
        - 60_000;
    sqlx::query(
        "UPDATE supervisor_goals SET verify_judge_first_failed_at_ms = ? WHERE goal_id = ?",
    )
    .bind(began)
    .bind(&goal)
    .execute(&pool)
    .await
    .unwrap();

    let idle = ScriptedModel::new(&[]);
    for _ in 0..2 {
        assert_eq!(
            grade(&pool, &goal, &idle, &control).await,
            skip(RETRY_NOT_DUE)
        );
    }
    assert!(
        idle.prompts().is_empty(),
        "no judge call before the retry is due"
    );
    let (failures, _, first, alerted) = judge_streak(&pool, &goal).await;
    assert_eq!((failures, first), (1, Some(began)));
    assert!(alerted.is_some());
    let lines = judge_lines(&pool).await;
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert_eq!(lines[0].0, judge_failing_key(&goal, began));
}

/// A grading that fails after the owner moved the goal records no backoff on the new revision
/// and answers a conflict, so the moved goal is read again.
#[tokio::test]
async fn a_failure_after_the_goal_moved_is_a_revision_conflict() {
    let (pool, goal, control, _repo) = verifying_goal().await;
    let (entered_tx, mut entered) = mpsc::unbounded_channel();
    let gate = Arc::new(Notify::new());
    let model = Arc::new(ScriptedModel::with(&[], Some((entered_tx, gate.clone()))));
    let driver = Arc::new(CompletionDriver::new(
        pool.clone(),
        ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        judge(&pool, model.clone()),
        control.clone(),
        HOST,
    ));
    let grading = {
        let driver = driver.clone();
        let goal = goal.clone();
        tokio::spawn(async move { driver.verify(&goal).await })
    };
    timeout(DEADLINE, entered.recv())
        .await
        .expect("the judge was asked")
        .unwrap();
    let verifying = goal_of(&pool, &goal).await.unwrap().unwrap();
    revise_goal(
        &pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        &goal,
        verifying.revision,
    )
    .await
    .unwrap();
    gate.notify_one();
    let failed = timeout(DEADLINE, grading).await.unwrap().unwrap().unwrap();
    assert_eq!(failed, skip(REVISION_CONFLICT));
    assert_eq!(judge_streak(&pool, &goal).await, (0, None, None, None));
}

#[tokio::test]
async fn a_stale_decision_cannot_overwrite_an_owner_correction() {
    let pool = owner_pool().await;
    let (goal, lane) = admit(&pool, "m-1", None).await;
    let control = idle_control();
    dispatcher(&pool, control.clone(), PANE).drain().await;
    let _repo = use_clean_repo(&pool, &lane, "READY").await;
    settle(&pool, PANE, 1_000).await;
    let running = goal_of(&pool, &goal).await.unwrap().unwrap();
    transition_goal(
        &pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        &goal,
        running.revision,
        RunState::Running,
        RunState::Verifying,
        None,
    )
    .await
    .unwrap();

    let (entered_tx, mut entered) = mpsc::unbounded_channel();
    let gate = Arc::new(Notify::new());
    let model = Arc::new(ScriptedModel::with(
        &[ASSESS_COMPLETE, CONVERGED],
        Some((entered_tx, gate.clone())),
    ));
    let driver = Arc::new(CompletionDriver::new(
        pool.clone(),
        ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        judge(&pool, model.clone()),
        control.clone(),
        HOST,
    ));
    let grading = {
        let driver = driver.clone();
        let goal = goal.clone();
        tokio::spawn(async move { driver.verify(&goal).await })
    };
    timeout(DEADLINE, entered.recv())
        .await
        .expect("the judge was asked")
        .unwrap();

    // The owner corrects while the judge is deciding.
    let verifying = goal_of(&pool, &goal).await.unwrap().unwrap();
    let corrected = revise_goal(
        &pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        &goal,
        verifying.revision,
    )
    .await
    .unwrap();
    let instruction = enqueue_dispatch(
        &pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        &goal,
        corrected.revision,
        "Write DONE instead.",
    )
    .await
    .unwrap();
    gate.notify_one();
    let stale = timeout(DEADLINE, grading).await.unwrap().unwrap().unwrap();
    assert_eq!(
        stale,
        Verification::Skipped {
            code: REVISION_CONFLICT.into()
        }
    );
    let (state, _) = goal_state(&pool, &goal).await;
    assert_eq!(
        state,
        RunState::Verifying,
        "the stale complete wrote nothing"
    );
    assert_eq!(
        requirement_status(&pool, &lane).await.0,
        RequirementStatus::Pending
    );

    // Graded again, the pre-correction run is never evidence: the correction goes out.
    let next = driver.verify(&goal).await.unwrap();
    assert_eq!(
        next,
        Verification::Resumed {
            request_id: instruction.request_id.clone()
        }
    );
    let ready = ready_dispatches(&pool, 10).await.unwrap();
    assert_eq!(ready.len(), 1);
    assert_eq!(ready[0].request_id, instruction.request_id);
    assert_eq!(ready[0].goal_revision, corrected.revision);
    assert_eq!(model.prompts().len(), 2, "no judge call for a stale settle");
}

#[tokio::test]
async fn independent_goals_complete_independently_with_attached_evidence() {
    let pool = owner_pool().await;
    let control = idle_control();
    let (first, first_lane) = admit(&pool, "m-1", None).await;
    dispatcher(&pool, control.clone(), PANE).drain().await;
    let (second, second_lane) = admit(&pool, "m-2", None).await;
    dispatcher(&pool, control.clone(), "pane-sv-2")
        .drain()
        .await;
    let _repo = use_clean_repo(&pool, &first_lane, "READY").await;
    settle(&pool, PANE, 1_000).await;

    let model = ScriptedModel::new(&[ASSESS_COMPLETE, CONVERGED]);
    let scheduler = completion_scheduler(&pool, model, control.clone());
    scheduler.tick(epoch()).await.unwrap();
    close_claims(&pool).await;

    let (state, detail) = goal_state(&pool, &first).await;
    assert_eq!(state, RunState::Completed, "{detail}");
    let record: Value = serde_json::from_str(
        detail
            .strip_prefix(VERIFIED)
            .and_then(|rest| rest.strip_prefix(": "))
            .unwrap(),
    )
    .unwrap();
    let goal = goal_of(&pool, &first).await.unwrap().unwrap();
    assert_eq!(record["projectId"], json!(goal.project_id));
    assert_eq!(record["hostId"], json!(HOST));
    assert_eq!(record["goalRevision"], json!(goal.revision));
    assert!(record["runId"]
        .as_str()
        .unwrap()
        .starts_with(&format!("pty:{PANE}:")));
    assert_eq!(record["evidenceRefs"], json!(["git:clean", "sig:req:r1"]));
    let (status, evidence) = requirement_status(&pool, &first_lane).await;
    assert_eq!(status, RequirementStatus::Met);
    assert!(
        evidence.iter().any(|item| item.starts_with("run:")),
        "{evidence:?}"
    );

    assert_eq!(goal_state(&pool, &second).await.0, RunState::Running);
    assert_eq!(
        requirement_status(&pool, &second_lane).await.0,
        RequirementStatus::Pending
    );
    assert!(execution_binding_of(&pool, &second)
        .await
        .unwrap()
        .unwrap()
        .run_id
        .is_some());
}

/// The typing fence of the runtime this test thread's dispatcher runs under.
fn check_before_typing(request_id: &str) -> std::result::Result<(), &'static str> {
    ferryx_hub::supervisor::SupervisorRuntime::of_test_thread()
        .revocations()
        .check_before_typing(request_id)
}

/// A local target that waits for its pane after the claim was confirmed, then asks the typing
/// fence inside its input step, as the daemon's delivery does.
struct PaneWait {
    entered: mpsc::UnboundedSender<String>,
    ready: Arc<Notify>,
    typed: Mutex<Vec<String>>,
}

#[async_trait]
impl AgentControl for PaneWait {
    async fn execute(&self, _host_id: Option<&str>, _op: AgentOp) -> Result<Value> {
        Ok(json!({}))
    }

    async fn deliver(&self, send: &WorkerSend) -> Delivery {
        let _ = self.entered.send(send.request_id.clone());
        self.ready.notified().await;
        if check_before_typing(&send.request_id).is_err() {
            return Delivery::Refused {
                code: "CONTROL_CONFLICT".into(),
            };
        }
        self.typed.lock().unwrap().push(send.request_id.clone());
        Delivery::Started(StartReceipt {
            request_id: send.request_id.clone(),
            session_id: send.session_id.clone(),
            run_id: ferryx_hub::agent_control::pty_run_id(&send.session_id, EPOCH, 1),
        })
    }
}

async fn claimed_send_waiting_for_its_pane(
    pool: &SqlitePool,
) -> (
    Arc<PaneWait>,
    Arc<Notify>,
    String,
    tokio::task::JoinHandle<Vec<DispatchResult>>,
) {
    let (entered_tx, mut entered) = mpsc::unbounded_channel();
    let ready = Arc::new(Notify::new());
    let control = Arc::new(PaneWait {
        entered: entered_tx,
        ready: ready.clone(),
        typed: Mutex::new(Vec::new()),
    });
    let dispatch = dispatcher(pool, control.clone(), PANE);
    let drain = tokio::spawn(async move { dispatch.drain().await });
    let request_id = timeout(DEADLINE, entered.recv())
        .await
        .expect("the claimed send reached the pane wait")
        .unwrap();
    (control, ready, request_id, drain)
}

async fn dispatch_state(pool: &SqlitePool, request_id: &str) -> String {
    sqlx::query_scalar("SELECT state FROM supervisor_dispatches WHERE request_id = ?")
        .bind(request_id)
        .fetch_one(pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn an_owner_pause_stops_a_claimed_send_that_waits_for_its_pane() {
    let pool = owner_pool().await;
    let (goal, _) = admit(&pool, "m-1", None).await;
    let (control, ready, request_id, drain) = claimed_send_waiting_for_its_pane(&pool).await;
    let claimed = goal_of(&pool, &goal).await.unwrap().unwrap();
    assert_eq!(claimed.run_state, RunState::Dispatching);
    transition_goal(
        &pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        &goal,
        claimed.revision,
        RunState::Dispatching,
        RunState::Paused,
        Some("owner paused"),
    )
    .await
    .unwrap();
    ready.notify_one();
    let results = timeout(DEADLINE, drain).await.unwrap().unwrap();
    assert!(
        matches!(results.as_slice(), [DispatchResult::Released { code, .. }] if code == "SUPERSEDED"),
        "{results:?}"
    );
    assert!(
        control.typed.lock().unwrap().is_empty(),
        "nothing was typed"
    );
    assert_eq!(dispatch_state(&pool, &request_id).await, "released");
    assert_eq!(goal_state(&pool, &goal).await.0, RunState::Paused);
    assert!(
        check_before_typing(&request_id).is_ok(),
        "the fence entry is dropped"
    );
}

#[tokio::test]
async fn a_lane_pause_stops_a_claimed_send_that_waits_for_its_pane() {
    let pool = owner_pool().await;
    let (goal, lane) = admit(&pool, "m-1", None).await;
    let (control, ready, request_id, drain) = claimed_send_waiting_for_its_pane(&pool).await;
    assert!(ferryx_hub::lanes::pause::pause(
        &pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        &lane,
        "owner"
    )
    .await
    .unwrap());
    ready.notify_one();
    let results = timeout(DEADLINE, drain).await.unwrap().unwrap();
    assert!(
        matches!(results.as_slice(), [DispatchResult::Held { state: RunState::Paused, detail, .. }] if detail.starts_with(LANE_PAUSED)),
        "{results:?}"
    );
    assert!(
        control.typed.lock().unwrap().is_empty(),
        "nothing was typed"
    );
    assert_eq!(dispatch_state(&pool, &request_id).await, "released");
    assert_eq!(goal_state(&pool, &goal).await.0, RunState::Paused);
}

#[tokio::test]
async fn cancel_is_not_pause() {
    let pool = owner_pool().await;
    let control = Arc::new(RecordingControl::observing());
    let (paused, paused_lane) = admit(&pool, "m-1", None).await;
    dispatcher(&pool, control.clone(), PANE).drain().await;
    let (cancelled, _) = admit(&pool, "m-2", None).await;
    dispatcher(&pool, control.clone(), "pane-sv-2")
        .drain()
        .await;

    // Pause gates new sends and decisions; the running worker is left alone and resumes.
    let running = goal_of(&pool, &paused).await.unwrap().unwrap();
    let held = transition_goal(
        &pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        &paused,
        running.revision,
        RunState::Running,
        RunState::Paused,
        Some("owner paused"),
    )
    .await
    .unwrap();
    assert!(execution_binding_of(&pool, &paused)
        .await
        .unwrap()
        .unwrap()
        .run_id
        .is_some());
    assert!(
        !control
            .ops()
            .iter()
            .any(|(_, op)| matches!(op, AgentOp::Stop { .. })),
        "a pause never stops a worker"
    );
    transition_goal(
        &pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        &paused,
        held.revision,
        RunState::Paused,
        RunState::Running,
        Some("owner resumed"),
    )
    .await
    .unwrap();
    assert!(held.revision > running.revision);

    // A paused lane gates an ongoing decision: no judge call, nothing written.
    let resumed = goal_of(&pool, &paused).await.unwrap().unwrap();
    settle(&pool, PANE, 1_000).await;
    transition_goal(
        &pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        &paused,
        resumed.revision,
        RunState::Running,
        RunState::Verifying,
        None,
    )
    .await
    .unwrap();
    ferryx_hub::lanes::pause::pause(
        &pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        &paused_lane,
        "owner",
    )
    .await
    .unwrap();
    let model = ScriptedModel::new(&[]);
    let driver = CompletionDriver::new(
        pool.clone(),
        ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        judge(&pool, model.clone()),
        control.clone(),
        HOST,
    );
    assert_eq!(
        driver.verify(&paused).await.unwrap(),
        Verification::Skipped {
            code: LANE_PAUSED.into()
        }
    );
    assert!(model.prompts().is_empty());

    // Cancel is terminal: it never resumes and is never graded.
    let live = goal_of(&pool, &cancelled).await.unwrap().unwrap();
    let ended = transition_goal(
        &pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        &cancelled,
        live.revision,
        RunState::Running,
        RunState::Cancelled,
        Some("owner cancelled"),
    )
    .await
    .unwrap();
    let resume = transition_goal(
        &pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        &cancelled,
        ended.revision,
        RunState::Cancelled,
        RunState::Running,
        None,
    )
    .await
    .unwrap_err();
    assert!(
        matches!(resume, SupervisorError::IllegalTransition { .. }),
        "{resume}"
    );
    assert_eq!(
        driver.verify(&cancelled).await.unwrap(),
        Verification::Skipped {
            code: "cancelled".into()
        }
    );
}

fn question(prompt_id: &str, options: &[&str]) -> WorkerPrompt {
    WorkerPrompt {
        prompt_id: prompt_id.into(),
        kind: PromptKind::Question,
        screen_readable: true,
        options: options.iter().map(|label| (*label).to_owned()).collect(),
    }
}

fn decided(revision: i64, prompt_id: &str, label: &str, source: DecisionSource) -> PromptDecision {
    PromptDecision {
        goal_revision: revision,
        prompt_id: prompt_id.into(),
        option_label: label.into(),
        source,
    }
}

#[test]
fn a_routine_question_is_answered_only_from_a_current_decision_with_its_exact_prompt_and_label() {
    let prompt = question("p-7", &["Use tabs", "Use spaces"]);
    let decisions = [decided(3, "p-7", "Use spaces", DecisionSource::Contract)];
    assert_eq!(
        routine_answer(&prompt, 3, &decisions, PromptSource::TypedEvent),
        AnswerDecision::Answer {
            prompt_id: "p-7".into(),
            option_index: 1,
            option_label: "Use spaces".into(),
            source: DecisionSource::Contract,
        }
    );
    // An owner correction moved the revision: the old decision no longer answers.
    assert_eq!(
        routine_answer(&prompt, 4, &decisions, PromptSource::TypedEvent),
        AnswerDecision::Owner {
            reason: OwnerReason::NoCurrentDecision
        }
    );
    // Another prompt id, or a label that is not exactly offered, goes to the owner.
    assert_eq!(
        routine_answer(
            &question("p-8", &["Use tabs", "Use spaces"]),
            3,
            &decisions,
            PromptSource::TypedEvent
        ),
        AnswerDecision::Owner {
            reason: OwnerReason::NoCurrentDecision
        }
    );
    assert_eq!(
        routine_answer(
            &question("p-7", &["Use tabs", "use spaces"]),
            3,
            &decisions,
            PromptSource::TypedEvent
        ),
        AnswerDecision::Owner {
            reason: OwnerReason::LabelNotOffered
        }
    );
    let split = [
        decided(3, "p-7", "Use spaces", DecisionSource::Contract),
        decided(3, "p-7", "Use tabs", DecisionSource::Owner),
    ];
    assert_eq!(
        routine_answer(&prompt, 3, &split, PromptSource::TypedEvent),
        AnswerDecision::Owner {
            reason: OwnerReason::ConflictingDecisions
        }
    );
    // A screen-only prompt is never answered, whatever its text or the decisions say.
    let screen_only = WorkerPrompt {
        screen_readable: true,
        ..prompt.clone()
    };
    assert_eq!(
        routine_answer(&screen_only, 3, &decisions, PromptSource::ObserveOnly),
        AnswerDecision::Owner {
            reason: OwnerReason::UntypedPrompt
        }
    );
}

#[test]
fn a_permission_prompt_always_goes_to_the_owner() {
    for kind in [PromptKind::Permission, PromptKind::Approval] {
        let prompt = WorkerPrompt {
            kind,
            ..question("p-9", &["Allow", "Deny"])
        };
        let decisions = [decided(1, "p-9", "Allow", DecisionSource::Owner)];
        assert_eq!(
            routine_answer(&prompt, 1, &decisions, PromptSource::TypedEvent),
            AnswerDecision::Owner {
                reason: OwnerReason::PermissionRequired
            },
            "{kind:?}"
        );
    }
}

async fn assert_settling_turn_outcome(completed: bool) {
    use ferryx_hub::supervisor::lessons::{record, LessonDomain, LessonDraft};

    let pool = owner_pool().await;
    let project: String = sqlx::query_scalar("SELECT project_id FROM supervisor_projects")
        .fetch_one(&pool)
        .await
        .unwrap();
    let lesson = record(
        &pool,
        LessonDraft {
            domain: LessonDomain::Goal,
            project: &project,
            rule: "Run the verifier before reporting success",
            rationale: "settlement fixture",
            keywords: "verify",
            evidence_ref: "goal:fixture",
        },
        |_| true,
    )
    .await
    .unwrap()
    .unwrap();
    let (goal, lane) = admit(&pool, "m-settlement", Some(1)).await;
    let (other, _) = admit(&pool, "m-other", None).await;
    let control = idle_control();
    let dispatch = dispatcher(&pool, control.clone(), PANE);
    // An unrelated held goal's turn must remain open.
    transition_goal(
        &pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        &other,
        1,
        RunState::Ready,
        RunState::Paused,
        Some("owner hold"),
    )
    .await
    .unwrap();
    dispatch.drain().await;
    let repo = use_clean_repo(&pool, &lane, "NOT READY").await;
    let answers = if completed {
        vec![ASSESS_CONTINUE, ASSESS_COMPLETE, CONVERGED]
    } else {
        vec![ASSESS_CONTINUE, ASSESS_CONTINUE, "{}"]
    };
    let scheduler = completion_scheduler(&pool, ScriptedModel::new(&answers), control);
    settle(&pool, PANE, 1_000).await;
    scheduler.tick(epoch()).await.unwrap();
    dispatch.drain().await;
    if completed {
        std::fs::write(repo.0.join("result.txt"), "READY").unwrap();
    }
    settle(&pool, PANE, 2_000).await;
    scheduler
        .tick(epoch() + chrono::Duration::seconds(1))
        .await
        .unwrap();
    close_claims(&pool).await;
    let expected = if completed { "helped" } else { "hurt" };
    assert_eq!(
        goal_state(&pool, &goal).await.0,
        if completed {
            RunState::Completed
        } else {
            RunState::AwaitingOwner
        }
    );
    let rows: Vec<(String,)> = sqlx::query_as(
        "SELECT i.outcome FROM supervisor_memory_injections i
         JOIN supervisor_dispatches d ON 'turn:' || d.request_id = i.subject_ref
         WHERE d.goal_id = ? ORDER BY d.id",
    )
    .bind(&goal)
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(rows, vec![("neutral".into(),), (expected.into(),)]);
    let other_settled: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM supervisor_memory_injections i
         JOIN supervisor_dispatches d ON 'turn:' || d.request_id = i.subject_ref
         WHERE d.goal_id = ? AND i.settled_at IS NOT NULL",
    )
    .bind(&other)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(other_settled, 0);
    let rollup: (String, i64) = sqlx::query_as(
        "SELECT outcome, COUNT(*) FROM supervisor_memory_injections
         WHERE subject_ref = ? AND settled_at IS NOT NULL",
    )
    .bind(format!("goal:{goal}"))
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(rollup, (expected.into(), 1));
    let counts: (i64, i64) =
        sqlx::query_as("SELECT helped, hurt FROM supervisor_memory WHERE memory_id = ?")
            .bind(&lesson.id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(counts, if completed { (1, 0) } else { (0, 1) });
    // A later scheduler pass cannot count the same rollup again.
    scheduler
        .tick(epoch() + chrono::Duration::seconds(2))
        .await
        .unwrap();
    let after: (i64, i64) =
        sqlx::query_as("SELECT helped, hurt FROM supervisor_memory WHERE memory_id = ?")
            .bind(&lesson.id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(after, counts);
}

#[tokio::test]
async fn completed_goal_credits_last_turn_and_closes_earlier_turn_neutral() {
    assert_settling_turn_outcome(true).await;
}

/// The blind convergence verdict is advisory. A goal the model calls complete, whose own check
/// passed while evidence was collected, is not verified done when the live re-check at the
/// settlement gate fails: the goal is held and the lane is not `verified_done`.
#[tokio::test]
async fn a_converged_goal_with_a_failing_check_is_not_verified_done() {
    let pool = owner_pool().await;
    let (goal, lane) = admit(&pool, "m-1", None).await;
    let control = idle_control();
    dispatcher(&pool, control.clone(), PANE).drain().await;
    // The committed verifier passes while `poisoned` is absent, so the check Ferryx runs while
    // collecting evidence passes; the gate's live re-check is the one after the poison lands.
    let repo = use_poison_repo(&pool, &lane, "READY").await;
    settle(&pool, PANE, 1_000).await;

    // The first grading turn is the barrier: evidence is already collected by then, so writing
    // the poison here is invisible to the model and visible to the gate.
    let (entered, mut entered_rx) = mpsc::unbounded_channel();
    let gate = Arc::new(Notify::new());
    let model = Arc::new(ScriptedModel::with(
        &[ASSESS_COMPLETE, CONVERGED],
        Some((entered, gate.clone())),
    ));
    let scheduler = completion_scheduler(&pool, model, control);
    let ticking = tokio::spawn(async move { scheduler.tick(epoch()).await });
    timeout(DEADLINE, entered_rx.recv())
        .await
        .expect("the grading turn starts")
        .expect("the grading turn reports itself");
    std::fs::write(repo.0.join("poisoned"), "now failing").unwrap();
    gate.notify_one();
    timeout(DEADLINE, ticking)
        .await
        .expect("the tick finishes")
        .expect("the tick does not fail")
        .unwrap();
    // The grading converged on the check it saw pass: a claim, not a completion.
    assert_eq!(goal_state(&pool, &goal).await.0, RunState::Verifying);
    close_claims(&pool).await;
    let (state, detail) = goal_state(&pool, &goal).await;
    assert_eq!(state, RunState::Ready, "{detail}");
    assert!(detail.starts_with(SETTLE_REFUSED), "{detail}");
    let instruction = latest_instruction(&pool, &goal).await;
    assert!(
        instruction.contains("done signal failed now"),
        "the failing live check is named to the worker: {instruction}"
    );
    let status: String = sqlx::query_scalar("SELECT status FROM lanes WHERE key = ?")
        .bind(&lane)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_ne!(status, "verified_done");
}

#[tokio::test]
async fn turn_limit_hurts_latest_settled_turn_without_double_counting_rollup() {
    assert_settling_turn_outcome(false).await;
}

/// A worker that may push and commits after its grading converged has unsent work when the window closes:
/// the unpushed commit refuses the close and the goal goes back to its worker.
#[tokio::test]
async fn an_unpushed_commit_after_the_claim_blocks_the_close() {
    let pool = owner_pool().await;
    let (goal, lane) = admit(&pool, "m-1", None).await;
    sqlx::query("UPDATE supervisor_goals SET operation_grant = ? WHERE goal_id = ?")
        .bind(r#"["edit","test","commit","push"]"#)
        .bind(&goal)
        .execute(&pool)
        .await
        .unwrap();
    let control = idle_control();
    dispatcher(&pool, control.clone(), PANE).drain().await;
    let repo = use_clean_repo(&pool, &lane, "READY").await;
    settle(&pool, PANE, 1_000).await;
    let model = ScriptedModel::new(&[ASSESS_COMPLETE, CONVERGED]);
    completion_scheduler(&pool, model, control)
        .tick(epoch())
        .await
        .unwrap();
    assert_eq!(goal_state(&pool, &goal).await.0, RunState::Verifying);
    std::fs::write(repo.0.join("later.txt"), "work").unwrap();
    git(&repo.0, &["add", "later.txt"]);
    git(&repo.0, &["commit", "-q", "-m", "unpushed"]);

    let settled = close_claims(&pool).await;
    assert!(
        matches!(settled.as_slice(), [ferryx_hub::lanes::settle::Settlement::Objected { reasons }] if !reasons.is_empty()),
        "{settled:?}"
    );
    let (state, detail) = goal_state(&pool, &goal).await;
    assert_eq!(state, RunState::Ready, "{detail}");
    assert!(detail.starts_with(SETTLE_REFUSED), "{detail}");
    let status: String = sqlx::query_scalar("SELECT status FROM lanes WHERE key = ?")
        .bind(&lane)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_ne!(status, "verified_done");
}

/// A crash after a settled claim committed the goal's completion and the close intent, but
/// before the lane's session and worktree were closed, resumes that close at the next start
/// without re-running any check.
#[tokio::test]
async fn a_crash_after_the_claim_completes_resumes_the_recorded_close() {
    let pool = owner_pool().await;
    let (goal, lane) = admit(&pool, "m-1", None).await;
    let control = idle_control();
    dispatcher(&pool, control.clone(), PANE).drain().await;
    let repo = use_clean_repo(&pool, &lane, "READY").await;
    settle(&pool, PANE, 1_000).await;
    let model = ScriptedModel::new(&[ASSESS_COMPLETE, CONVERGED]);
    completion_scheduler(&pool, model, control)
        .tick(epoch())
        .await
        .unwrap();

    // The settlement's commit, then the crash: nothing after it ran.
    let closed = ferryx_hub::supervisor::settlement::complete_claim(
        &pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        &lane,
        Utc::now(),
    )
    .await
    .unwrap();
    assert_eq!(
        closed,
        ferryx_hub::supervisor::settlement::ClaimClose::Completed
    );
    assert_eq!(goal_state(&pool, &goal).await.0, RunState::Completed);
    let intent: Option<String> =
        sqlx::query_scalar("SELECT close_intent_json FROM lanes WHERE key = ?")
            .bind(&lane)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(intent.is_some(), "the close intent committed with the goal");
    // A check that would fail now: the resume must not re-run it.
    std::fs::write(repo.0.join("result.txt"), "BROKEN").unwrap();

    let resumed = ferryx_hub::lanes::settle_driver::resume_recorded_close_intents(&pool, None)
        .await
        .unwrap();
    assert_eq!(
        resumed, 1,
        "the interrupted close is finished from its intent"
    );
    // Finished, not re-decided: the check that fails now objected to nothing.
    let status: String = sqlx::query_scalar("SELECT status FROM lanes WHERE key = ?")
        .bind(&lane)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(status, "verified_done");
    let objections: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM lane_events WHERE lane_key = ? AND kind = 'settlement_objection'",
    )
    .bind(&lane)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(objections, 0);
    assert_eq!(goal_state(&pool, &goal).await.0, RunState::Completed);
}

/// A run told to end with the five-part report whose typed `finished` report lacks parts is sent
/// back for them before any model grades it. The screen is never read for the report: a full
/// report written only on the screen does not count.
#[tokio::test]
async fn a_run_without_the_final_report_is_sent_back_for_it() {
    let pool = owner_pool().await;
    let (goal, lane) = admit(&pool, "m-1", None).await;
    let control = idle_control();
    show_screen(
        &control,
        &format!(
            "$ sh verify.sh\nall checks passed, READY\n{}",
            REPORT_ROWS.join("\n")
        ),
    );
    dispatcher(&pool, control.clone(), PANE).drain().await;
    let _repo = use_clean_repo(&pool, &lane, "READY").await;
    worker_reports(
        &pool,
        HOST,
        PANE,
        "Result: done\nChecks run: sh verify.sh (exit 0)",
    )
    .await;
    settle_quietly(&pool, PANE, 1_000).await;
    let model = ScriptedModel::new(&[]);
    completion_scheduler(&pool, model.clone(), control)
        .tick(epoch())
        .await
        .unwrap();

    let (state, detail) = goal_state(&pool, &goal).await;
    assert!(detail.starts_with(REPORT_INCOMPLETE), "{state:?}: {detail}");
    assert_eq!(
        model.prompts().len(),
        0,
        "no model grades a run without its report"
    );
    let instruction = latest_instruction(&pool, &goal).await;
    assert!(
        instruction.contains("missing Changes, Checks not run, Handoff"),
        "the missing parts are named: {instruction}"
    );
    assert!(instruction.contains("lane_report"), "{instruction}");
}

/// A run whose worker filed no typed final report misses all five parts, whatever its screen says.
#[tokio::test]
async fn a_run_with_the_report_only_on_screen_is_sent_back_for_it() {
    let pool = owner_pool().await;
    let (goal, lane) = admit(&pool, "m-1", None).await;
    let control = idle_control();
    show_screen(&control, &REPORT_ROWS.join("\n"));
    dispatcher(&pool, control.clone(), PANE).drain().await;
    let _repo = use_clean_repo(&pool, &lane, "READY").await;
    settle_quietly(&pool, PANE, 1_000).await;
    let model = ScriptedModel::new(&[]);
    completion_scheduler(&pool, model.clone(), control)
        .tick(epoch())
        .await
        .unwrap();

    let (state, detail) = goal_state(&pool, &goal).await;
    assert!(detail.starts_with(REPORT_INCOMPLETE), "{state:?}: {detail}");
    assert_eq!(model.prompts().len(), 0);
    assert!(latest_instruction(&pool, &goal)
        .await
        .contains("missing Result, Changes, Checks run, Checks not run, Handoff"),);
}

/// A typed final report needs all five labelled parts, each starting its own line.
#[test]
fn a_typed_final_report_needs_all_five_labelled_parts() {
    use ferryx_hub::supervisor::completion::report_gaps;
    let full = "Result: the build passes\n- **Changes:** src/lib.rs\n  Checks run: cargo test (ok)\n  Checks not run: none\n  Handoff: nothing open";
    assert!(report_gaps(full).is_empty(), "{:?}", report_gaps(full));
    let partial = "Result: done\nChecks run: cargo test\nthe Changes: are inline";
    assert_eq!(
        report_gaps(partial),
        vec!["Changes", "Checks not run", "Handoff"]
    );
    assert_eq!(report_gaps("").len(), 5);
}

/// A requirement whose only check is the owner's confirmation is never graded by a model nor
/// claimed: the goal waits for the owner with the question.
#[tokio::test]
async fn an_owner_confirms_requirement_waits_for_the_owner() {
    let pool = owner_pool().await;
    let question = ferryx_hub::supervisor::app_work::owner_confirmation("the README reads well");
    let work = SubmitWork {
        project_id: None,
        host_id: None,
        kind: None,
        title: "Polish the README".into(),
        instruction: "Polish the README.".into(),
        requirements: vec![ferryx_hub::supervisor::app_work::requirement_spec(
            0,
            "the README reads well",
            &question,
        )],
        cwd: None,
        operations: OperationClass::BASELINE.to_vec(),
        turn_limit: None,
    };
    let goal = match submit_work(
        &pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        &actor("m-1"),
        &work,
    )
    .await
    .unwrap()
    {
        SubmitOutcome::Admitted(admitted) => admitted.receipt.goal_id,
        other => panic!("expected an admitted goal, got {other:?}"),
    };
    let lane = goal_of(&pool, &goal).await.unwrap().unwrap().lane_key;
    let control = idle_control();
    dispatcher(&pool, control.clone(), PANE).drain().await;
    let _repo = use_clean_repo(&pool, &lane, "READY").await;
    settle(&pool, PANE, 1_000).await;
    let model = ScriptedModel::new(&[]);
    completion_scheduler(&pool, model.clone(), control)
        .tick(epoch())
        .await
        .unwrap();

    let (state, detail) = goal_state(&pool, &goal).await;
    assert_eq!(state, RunState::AwaitingOwner, "{detail}");
    assert!(detail.starts_with(OWNER_CONFIRMS), "{detail}");
    assert!(
        detail.contains("Is this done: the README reads well?"),
        "{detail}"
    );
    assert_eq!(model.prompts().len(), 0);
    let claimed: Option<String> =
        sqlx::query_scalar("SELECT goal_claim_json FROM lanes WHERE key = ?")
            .bind(&lane)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(
        claimed, None,
        "nothing is claimed for the owner's own check"
    );
}
