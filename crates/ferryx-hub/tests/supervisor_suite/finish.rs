//! A split goal's finish: a real merge conflict between two parts, a whole check that fails
//! although every part succeeded, a review that rejects the change, and one report after a
//! crash. No test sleeps: a review's end is awaited on the goal-change channel.
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::Value;
use sqlx::SqlitePool;
use tokio::sync::mpsc;
use tokio::time::timeout;

use super::completion::{git, judge, ScriptedModel, ASSESS_COMPLETE, HOST};
use ferryx_hub::agent_control::RecordingControl;
use ferryx_hub::error::Result;
use ferryx_hub::goals::contract::RequirementSpec;
use ferryx_hub::goals::types::GoalMode;
use ferryx_hub::lanes::state::{self as lane, LaneStatus, GOAL_CONVERGED_REASON};
use ferryx_hub::spend_guard::hold;
use ferryx_hub::supervisor::admission::OperationClass;
use ferryx_hub::supervisor::completion::{
    CompletionDriver, Verification, REVIEW_DEFECTS, REVIEW_PENDING,
};
use ferryx_hub::supervisor::goal_report::report_settled;
use ferryx_hub::supervisor::orchestration::{AgentHost, HarnessInfo, RunEnd, RunEvent, RunRequest};
use ferryx_hub::supervisor::owner_commands::resume;
use ferryx_hub::supervisor::parts_finish::{
    committed_files, integrate, merge_when_allowed, Integration,
};
use ferryx_hub::supervisor::{
    admit_request_bound, bind_project_host, create_project, ensure_identity, goal_of, AdmitRequest,
    AdmitTerms, ChannelProvider, ExecutionKind, ExecutionTarget, RunState, SupervisorRuntime,
};

const OWNER: &str = "slack:T1:U-owner";
const DEADLINE: Duration = Duration::from_secs(10);
const CONVERGED: &str =
    r#"{"requirements":[{"req_id":"r1","met":true,"evidence_refs":["sig:req:r1"]}]}"#;

/// How a harness ends every run instead of reviewing.
#[derive(Clone, Copy)]
enum UsedUp {
    Fails(&'static str),
    Asks(&'static str),
}

/// Answers every review with a rejection.
#[derive(Default)]
struct Reviewer {
    requests: Mutex<Vec<RunRequest>>,
    /// The harnesses that do not review.
    used_up: Mutex<HashMap<&'static str, UsedUp>>,
    /// The first run ends because nobody is signed in.
    first_signed_out: bool,
}

#[async_trait]
impl AgentHost for Reviewer {
    async fn harnesses(&self) -> Result<Vec<HarnessInfo>> {
        Ok(["author", "other", "spare"]
            .into_iter()
            .map(|id| HarnessInfo {
                id: id.into(),
                available: true,
                ..HarnessInfo::default()
            })
            .collect())
    }
    async fn run(&self, request: RunRequest) -> Result<mpsc::Receiver<RunEvent>> {
        let used_up = self
            .used_up
            .lock()
            .unwrap()
            .get(request.harness_id.as_str())
            .copied();
        let first = {
            let mut requests = self.requests.lock().unwrap();
            requests.push(request);
            requests.len() == 1
        };
        let (events, receiver) = mpsc::channel(1);
        let failure = match used_up {
            Some(UsedUp::Asks(title)) => {
                let question = RunEvent::NeedsAnswer {
                    request_id: "question".into(),
                    prompt: serde_json::json!({ "title": title }),
                };
                events.try_send(question).unwrap();
                return Ok(receiver);
            }
            Some(UsedUp::Fails(message)) => Some(message),
            None => (first && self.first_signed_out).then_some("Internal error: api key revoked"),
        };
        if let Some(message) = failure {
            let end = RunEnd::Failed {
                code: "error".into(),
                message: message.into(),
            };
            events.try_send(RunEvent::Ended(end)).unwrap();
            return Ok(receiver);
        }
        let response = r#"{"pass":false,"defects":["the second half is missing"]}"#;
        events
            .try_send(RunEvent::Ended(RunEnd::Succeeded {
                response: response.into(),
            }))
            .unwrap();
        Ok(receiver)
    }
    async fn steer(&self, _: &str, _: &str) -> Result<()> {
        Ok(())
    }
    async fn answer(&self, _: &str, _: &str, _: Value) -> Result<()> {
        Ok(())
    }
    async fn stop(&self, _: &str) -> Result<()> {
        Ok(())
    }
    async fn close(&self, _: &str) -> Result<()> {
        Ok(())
    }
}

/// A temporary directory, removed when dropped.
struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

pub(super) struct Split {
    _dir: TempDir,
    pub(super) repo: PathBuf,
    pub(super) pool: SqlitePool,
    pub(super) rt: Arc<SupervisorRuntime>,
    supervisor_id: String,
    project_id: String,
    pub(super) parent: String,
}

pub(super) fn commit(tree: &Path, file: &str, text: &str) {
    std::fs::write(tree.join(file), text).unwrap();
    git(tree, &["add", "--", file]);
    git(tree, &["commit", "-q", "-m", file]);
}

impl Split {
    /// A repository and a parent goal whose whole check is that `wanted` is committed.
    pub(super) async fn new(wanted: &str) -> Self {
        ferryx_hub::lanes::worktree::isolate_test_env();
        let dir = TempDir(
            std::env::temp_dir().join(format!("ferryx-hub-finish-{}", uuid::Uuid::new_v4())),
        );
        // The parent's worktree is created beside the repository, so both stay inside `dir`.
        let repo = dir.0.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        git(&repo, &["config", "user.name", "qa"]);
        git(&repo, &["config", "user.email", "qa@example.invalid"]);
        commit(&repo, "base.txt", "base\n");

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
        let common = repo.join(".git").to_string_lossy().into_owned();
        bind_project_host(&pool, &project.project_id, HOST, &common)
            .await
            .unwrap();
        let mut split = Self {
            _dir: dir,
            repo,
            pool,
            rt: SupervisorRuntime::of_test_thread(),
            supervisor_id: identity.supervisor_id,
            project_id: project.project_id,
            parent: String::new(),
        };
        let check = serde_json::json!([{
            "kind": "command",
            "argv": ["git", "cat-file", "-e", format!("HEAD:{wanted}")],
        }]);
        split.parent = split.admit("parent", &check.to_string()).await;
        split
    }

    pub(super) async fn admit(&self, message: &str, verifier: &str) -> String {
        let request = AdmitRequest {
            supervisor_id: self.supervisor_id.clone(),
            owner_principal: OWNER.into(),
            source_adapter: ChannelProvider::DESKTOP,
            source_message_id: message.into(),
            body: "Add both halves".into(),
            project_id: self.project_id.clone(),
            channel_binding_id: None,
            target: ExecutionTarget {
                kind: ExecutionKind::Pty,
                host_id: HOST.into(),
            },
            title: message.into(),
            cwd: self.repo.to_string_lossy().into_owned(),
            instruction: "Add both halves.".into(),
            requirements: vec![RequirementSpec {
                id: "r1".into(),
                text: "both halves are there".into(),
                verifier: verifier.into(),
            }],
            mode: GoalMode::Full,
            turn_limit: 5,
            operation_grant: vec![OperationClass::Edit, OperationClass::Commit],
        };
        admit_request_bound(&self.pool, &self.rt, &request, &AdmitTerms::default(), None)
            .await
            .unwrap()
            .receipt
            .goal_id
    }

    /// A completed part whose lane branch `key` commits `file`.
    async fn part(&self, key: &str, position: i64, file: &str) -> String {
        git(&self.repo, &["checkout", "-q", "-b", key, "main"]);
        commit(&self.repo, file, &format!("{key}\n"));
        git(&self.repo, &["checkout", "-q", "main"]);
        let child = self.admit(key, "verify.sh exits 0").await;
        let goal = goal_of(&self.pool, &child).await.unwrap().unwrap();
        let repo = self.repo.to_string_lossy().into_owned();
        sqlx::query(
            "INSERT INTO lane_owned_worktrees(lane_key, path, state, repo, branch, origin_cwd)
             VALUES(?, ?, 'removed', ?, ?, ?)",
        )
        .bind(&goal.lane_key)
        .bind(format!("{repo}-{key}"))
        .bind(&repo)
        .bind(key)
        .bind(&repo)
        .execute(&self.pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO supervisor_goal_parts(child_goal_id, parent_goal_id, part_key, position,
                    write_scope) VALUES(?,?,?,?,?)",
        )
        .bind(&child)
        .bind(&self.parent)
        .bind(key)
        .bind(position)
        .bind(serde_json::json!([file]).to_string())
        .execute(&self.pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO supervisor_goal_runs(run_id, goal_id, attempt, harness_id, state,
                    created_at) VALUES(?, ?, 1, 'author', 'succeeded', '2026-12-25T00:00:00Z')",
        )
        .bind(format!("run-{key}"))
        .bind(&child)
        .execute(&self.pool)
        .await
        .unwrap();
        self.complete(&child).await;
        child
    }

    /// Completes a goal as a committed settlement does, without reporting it.
    pub(super) async fn complete(&self, goal_id: &str) {
        let goal = goal_of(&self.pool, goal_id).await.unwrap().unwrap();
        lane::transition(
            &self.pool,
            &goal.lane_key,
            LaneStatus::VerifiedDone,
            Some(GOAL_CONVERGED_REASON),
        )
        .await
        .unwrap();
        sqlx::query("UPDATE supervisor_goals SET run_state = 'completed' WHERE goal_id = ?")
            .bind(goal_id)
            .execute(&self.pool)
            .await
            .unwrap();
    }

    /// The parent's queued run settled and is about to be graded.
    pub(super) async fn settle_parent(&self, run_id: &str) {
        self.settle(&self.parent, run_id).await;
    }

    /// The goal's queued run settled and is about to be graded.
    pub(super) async fn settle(&self, goal_id: &str, run_id: &str) {
        sqlx::query(
            "INSERT INTO supervisor_goal_runs(run_id, goal_id, attempt, harness_id, fap_thread,
                    state, created_at, ended_at)
             SELECT ?1, ?2, COALESCE(MAX(attempt), 0) + 1, 'worker', 'thread', 'succeeded', ?3, ?3
               FROM supervisor_goal_runs WHERE goal_id = ?2",
        )
        .bind(run_id)
        .bind(goal_id)
        .bind(ferryx_hub::storage::now_rfc3339())
        .execute(&self.pool)
        .await
        .unwrap();
        let response = "Result: done\nChanges: committed\nChecks run: all\nChecks not run: none\nHandoff: none";
        sqlx::query("INSERT OR REPLACE INTO hub_meta(key, value) VALUES('run_response:' || ?, ?)")
            .bind(goal_id)
            .bind(response)
            .execute(&self.pool)
            .await
            .unwrap();
        sqlx::query(
            "UPDATE supervisor_dispatches SET state = 'settled', run_id = ?,
                    provider_session_id = 'thread', claimed_at = updated_at
              WHERE goal_id = ? AND state = 'ready'",
        )
        .bind(run_id)
        .bind(goal_id)
        .execute(&self.pool)
        .await
        .unwrap();
        sqlx::query("UPDATE supervisor_goals SET run_state = 'verifying' WHERE goal_id = ?")
            .bind(goal_id)
            .execute(&self.pool)
            .await
            .unwrap();
    }

    pub(super) fn driver(&self, answers: &[&str], host: Arc<dyn AgentHost>) -> CompletionDriver {
        CompletionDriver::new(
            self.pool.clone(),
            Arc::clone(&self.rt),
            judge(&self.pool, ScriptedModel::new(answers)),
            Arc::new(RecordingControl::default()),
            HOST,
        )
        .with_agent_host(host)
    }

    pub(super) async fn parent_tree(&self) -> PathBuf {
        self.tree_of(&self.parent).await
    }

    /// The goal's own worktree, created as the dispatcher would when it has none yet.
    pub(super) async fn tree_of(&self, goal_id: &str) -> PathBuf {
        let goal = goal_of(&self.pool, goal_id).await.unwrap().unwrap();
        let repo = self.repo.to_string_lossy().into_owned();
        ferryx_hub::lanes::worktree::create(&self.pool, &goal.lane_key, &repo)
            .await
            .unwrap();
        let cwd: String = sqlx::query_scalar("SELECT cwd FROM lanes WHERE key = ?")
            .bind(&goal.lane_key)
            .fetch_one(&self.pool)
            .await
            .unwrap();
        PathBuf::from(cwd)
    }
}

#[tokio::test]
async fn a_conflict_between_two_parts_is_left_for_the_integration_run() {
    let split = Split::new("shared.txt").await;
    split.part("part-a", 0, "shared.txt").await;
    split.part("part-b", 1, "shared.txt").await;
    let parent = goal_of(&split.pool, &split.parent).await.unwrap().unwrap();

    let Integration::Ready { brief, merged } = integrate(&split.pool, &parent).await.unwrap()
    else {
        panic!("both parts completed");
    };
    assert!(!merged);
    assert!(brief.contains("shared.txt") && brief.contains("part-b"));
    let tree = split.parent_tree().await;
    assert_ne!(
        tree, split.repo,
        "parts are merged in the parent's own tree"
    );

    commit(&tree, "shared.txt", "part-a\npart-b\n");
    assert!(matches!(
        integrate(&split.pool, &parent).await.unwrap(),
        Integration::Ready { merged: true, .. }
    ));
    assert_eq!(
        committed_files(&split.pool, &split.parent).await.unwrap(),
        Some(vec!["shared.txt".to_owned()])
    );
}

#[tokio::test]
async fn successful_parts_do_not_complete_a_parent_whose_whole_check_fails() {
    let split = Split::new("never-written.txt").await;
    split.part("part-a", 0, "a.txt").await;
    split.part("part-b", 1, "b.txt").await;
    split.settle_parent("run-1").await;
    let host = Arc::new(Reviewer::default());

    let verification = split
        .driver(&[ASSESS_COMPLETE, CONVERGED], host.clone())
        .verify(&split.parent)
        .await
        .unwrap();

    assert!(
        matches!(verification, Verification::Corrective { .. }),
        "{verification:?}"
    );
    assert!(host.requests.lock().unwrap().is_empty());
}

pub(super) async fn verify_after_review(split: &Split, driver: &CompletionDriver) -> Verification {
    let mut changes = split.rt.changes().subscribe();
    let pending = driver.verify(&split.parent).await.unwrap();
    assert_eq!(
        pending,
        Verification::Skipped {
            code: REVIEW_PENDING.into()
        }
    );
    timeout(DEADLINE, async {
        loop {
            changes.recv().await.unwrap();
            let running: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM supervisor_goal_runs WHERE state = 'running'",
            )
            .fetch_one(&split.pool)
            .await
            .unwrap();
            if running == 0 {
                break;
            }
        }
    })
    .await
    .unwrap();
    driver.verify(&split.parent).await.unwrap()
}

#[tokio::test]
async fn a_reviewer_that_is_not_signed_in_is_replaced_by_another() {
    let split = Split::new("a.txt").await;
    split.part("part-a", 0, "a.txt").await;
    split.part("part-b", 1, "b.txt").await;
    split.settle_parent("run-1").await;
    let host = Arc::new(Reviewer {
        first_signed_out: true,
        ..Reviewer::default()
    });
    let answers = [ASSESS_COMPLETE, CONVERGED].repeat(3);
    let driver = split.driver(&answers, host.clone());

    let again = verify_after_review(&split, &driver).await;
    assert_eq!(
        again,
        Verification::Skipped {
            code: REVIEW_PENDING.into()
        }
    );
    let reviewers: Vec<String> = sqlx::query_scalar(
        "SELECT harness_id FROM supervisor_goal_runs
          WHERE instr(run_id, 'review:') = 1 ORDER BY attempt",
    )
    .fetch_all(&split.pool)
    .await
    .unwrap();
    assert_eq!(reviewers.len(), 2);
    assert_ne!(reviewers[0], reviewers[1]);
}

async fn queued_reason(split: &Split) -> Option<String> {
    sqlx::query_scalar(
        "SELECT l.queued_reason FROM lanes l JOIN supervisor_goals g ON g.lane_key = l.key
          WHERE g.goal_id = ?",
    )
    .bind(&split.parent)
    .fetch_one(&split.pool)
    .await
    .unwrap()
}

/// Verifies again after each review run until the review is over; `Err` says why it waits.
async fn review_to_its_end(
    split: &Split,
    driver: &CompletionDriver,
) -> std::result::Result<Verification, String> {
    let mut changes = split.rt.changes().subscribe();
    timeout(DEADLINE, async {
        loop {
            let verification = driver.verify(&split.parent).await.unwrap();
            let pending = Verification::Skipped {
                code: REVIEW_PENDING.into(),
            };
            if verification != pending {
                return Ok(verification);
            }
            if let Some(why) = queued_reason(split).await {
                return Err(why);
            }
            loop {
                changes.recv().await.unwrap();
                let running: i64 = sqlx::query_scalar(
                    "SELECT COUNT(*) FROM supervisor_goal_runs WHERE state = 'running'",
                )
                .fetch_one(&split.pool)
                .await
                .unwrap();
                if running == 0 {
                    break;
                }
            }
        }
    })
    .await
    .unwrap()
}

/// The harnesses asked for a review since the last call.
fn take_reviewers(host: &Reviewer) -> Vec<String> {
    let requests = std::mem::take(&mut *host.requests.lock().unwrap());
    requests.into_iter().map(|run| run.harness_id).collect()
}

/// A review never waits for a used-up harness while another may start, on a new commit too.
#[tokio::test]
async fn a_review_goes_to_a_harness_that_is_not_held() {
    let split = Split::new("a.txt").await;
    split.part("part-a", 0, "a.txt").await;
    split.settle_parent("run-1").await;
    let host = Arc::new(Reviewer::default());
    let quota = UsedUp::Fails("429 quota exceeded");
    host.used_up.lock().unwrap().insert("other", quota);
    let answers = [ASSESS_COMPLETE, CONVERGED].repeat(10);
    let driver = split.driver(&answers, Arc::clone(&host));

    let first = review_to_its_end(&split, &driver).await;
    assert!(
        matches!(first, Ok(Verification::Corrective { .. })),
        "{first:?}"
    );
    assert_eq!(take_reviewers(&host), ["other", "spare"]);

    commit(&split.parent_tree().await, "fix.txt", "fix\n");
    split.settle_parent("run-2").await;
    let second = review_to_its_end(&split, &driver).await;
    assert!(
        matches!(second, Ok(Verification::Held { .. })),
        "{second:?}"
    );
    assert_eq!(take_reviewers(&host), ["spare"]);
    assert_eq!(queued_reason(&split).await, None);
}

/// A review that finds every plan used up waits, however often that happens: it uses up no attempt,
/// rules out no harness and asks the owner nothing. It goes on after his "resume".
#[tokio::test]
async fn a_review_that_meets_the_limit_waits_for_it() {
    let split = Split::new("a.txt").await;
    split.part("part-a", 0, "a.txt").await;
    split.settle_parent("run-1").await;
    let host = Arc::new(Reviewer::default());
    host.used_up.lock().unwrap().extend([
        ("author", UsedUp::Fails("429 quota exceeded")),
        ("other", UsedUp::Fails("401 extra usage is not enabled")),
        ("spare", UsedUp::Fails("Credit balance is too low")),
    ]);
    let answers = [ASSESS_COMPLETE, CONVERGED].repeat(20);
    let driver = split.driver(&answers, Arc::clone(&host));

    for _ in 0..2 {
        let why = review_to_its_end(&split, &driver).await.unwrap_err();
        assert!(why.starts_with("RUN_HELD: "), "{why}");
        assert_eq!(take_reviewers(&host), ["other", "spare", "author"]);
        let goal = goal_of(&split.pool, &split.parent).await.unwrap().unwrap();
        assert_eq!(goal.run_state, RunState::Verifying);
        assert!(resume(&split.pool).await.unwrap());
    }

    host.used_up.lock().unwrap().clear();
    let reviewed = review_to_its_end(&split, &driver).await;
    assert!(
        matches!(reviewed, Ok(Verification::Corrective { .. })),
        "{reviewed:?}"
    );
    assert_eq!(take_reviewers(&host), ["other"]);
    assert_eq!(queued_reason(&split).await, None);
}

/// One question with the words of an offer sends the review to another harness and holds nothing.
#[tokio::test]
async fn a_question_of_a_reviewer_does_not_hold_its_harness() {
    let split = Split::new("a.txt").await;
    split.part("part-a", 0, "a.txt").await;
    split.settle_parent("run-1").await;
    let host = Arc::new(Reviewer::default());
    let question = UsedUp::Asks("Should \"Change model\" also reset the session?");
    host.used_up.lock().unwrap().insert("other", question);
    let answers = [ASSESS_COMPLETE, CONVERGED].repeat(10);
    let driver = split.driver(&answers, Arc::clone(&host));

    let reviewed = review_to_its_end(&split, &driver).await;
    assert!(
        matches!(reviewed, Ok(Verification::Corrective { .. })),
        "{reviewed:?}"
    );
    assert_eq!(take_reviewers(&host), ["other", "spare"]);
    assert_eq!(hold(&split.pool, "other", None).await.unwrap(), None);
}

/// Reviews that only offer to spend end with the owner after three attempts.
#[tokio::test]
async fn a_review_that_keeps_offering_to_spend_goes_to_the_owner() {
    let split = Split::new("a.txt").await;
    split.part("part-a", 0, "a.txt").await;
    split.settle_parent("run-1").await;
    let host = Arc::new(Reviewer::default());
    let offer = UsedUp::Asks("Buy credits to continue?");
    let offers = ["author", "other", "spare"].map(|harness| (harness, offer));
    host.used_up.lock().unwrap().extend(offers);
    let answers = [ASSESS_COMPLETE, CONVERGED].repeat(10);
    let driver = split.driver(&answers, Arc::clone(&host));

    let reviewed = review_to_its_end(&split, &driver).await;
    assert!(
        matches!(
            reviewed,
            Ok(Verification::Held {
                state: RunState::AwaitingOwner,
                ..
            })
        ),
        "{reviewed:?}"
    );
    assert_eq!(take_reviewers(&host), ["other", "spare", "author"]);
}

#[tokio::test]
async fn a_rejected_review_goes_back_once_and_then_to_the_owner() {
    let split = Split::new("a.txt").await;
    split.part("part-a", 0, "a.txt").await;
    split.settle_parent("run-1").await;
    let host = Arc::new(Reviewer::default());
    let answers = [ASSESS_COMPLETE, CONVERGED].repeat(4);
    let driver = split.driver(&answers, host.clone());

    let first = verify_after_review(&split, &driver).await;
    assert!(
        matches!(first, Verification::Corrective { .. }),
        "{first:?}"
    );
    let goal = goal_of(&split.pool, &split.parent).await.unwrap().unwrap();
    assert!(goal.state_detail.unwrap().starts_with(REVIEW_DEFECTS));
    assert_eq!(host.requests.lock().unwrap()[0].harness_id, "other");

    commit(&split.parent_tree().await, "fix.txt", "fix\n");
    split.settle_parent("run-2").await;
    let second = verify_after_review(&split, &driver).await;
    assert!(
        matches!(
            second,
            Verification::Held {
                state: RunState::AwaitingOwner,
                ..
            }
        ),
        "{second:?}"
    );
}

#[tokio::test]
async fn a_crash_between_merge_and_report_still_gives_one_report() {
    let split = Split::new("a.txt").await;
    let child = split.part("part-a", 0, "a.txt").await;
    let parent = goal_of(&split.pool, &split.parent).await.unwrap().unwrap();
    integrate(&split.pool, &parent).await.unwrap();
    // The hub dies here; the restarted one merges again, then completes and reports.
    assert!(matches!(
        integrate(&split.pool, &parent).await.unwrap(),
        Integration::Ready { merged: true, .. }
    ));
    split.complete(&split.parent).await;

    assert!(!report_settled(&split.pool, &split.rt, &child)
        .await
        .unwrap());
    assert!(report_settled(&split.pool, &split.rt, &split.parent)
        .await
        .unwrap());
    assert!(!report_settled(&split.pool, &split.rt, &split.parent)
        .await
        .unwrap());

    let reports: Vec<String> = sqlx::query_scalar("SELECT text FROM supervisor_app_transcript")
        .fetch_all(&split.pool)
        .await
        .unwrap();
    assert_eq!(reports.len(), 1);
}

#[derive(Default)]
pub(super) struct PassingReviewer {
    pub(super) requests: Mutex<Vec<RunRequest>>,
}

#[async_trait]
impl AgentHost for PassingReviewer {
    async fn harnesses(&self) -> Result<Vec<HarnessInfo>> {
        Ok(["author", "other"]
            .into_iter()
            .map(|id| HarnessInfo {
                id: id.into(),
                available: true,
                ..HarnessInfo::default()
            })
            .collect())
    }
    async fn run(&self, request: RunRequest) -> Result<mpsc::Receiver<RunEvent>> {
        self.requests.lock().unwrap().push(request);
        let (events, receiver) = mpsc::channel(1);
        events
            .try_send(RunEvent::Ended(RunEnd::Succeeded {
                response: r#"{"pass":true}"#.into(),
            }))
            .unwrap();
        Ok(receiver)
    }
    async fn steer(&self, _: &str, _: &str) -> Result<()> {
        Ok(())
    }
    async fn answer(&self, _: &str, _: &str, _: Value) -> Result<()> {
        Ok(())
    }
    async fn stop(&self, _: &str) -> Result<()> {
        Ok(())
    }
    async fn close(&self, _: &str) -> Result<()> {
        Ok(())
    }
}

#[tokio::test]
async fn unsplit_goal_with_commit_is_reviewed_and_new_commit_blocks_completion() {
    let split = Split::new("a.txt").await;
    let tree = split.parent_tree().await;
    commit(&tree, "a.txt", "first\n");
    split.settle_parent("run-1").await;
    let host = Arc::new(PassingReviewer::default());
    let answers = [ASSESS_COMPLETE, CONVERGED].repeat(2);
    let driver = split.driver(&answers, host.clone());

    let verified = verify_after_review(&split, &driver).await;
    assert!(
        matches!(verified, Verification::Claimed { .. }),
        "{verified:?}"
    );
    assert_eq!(host.requests.lock().unwrap().len(), 1);
    assert!(
        ferryx_hub::supervisor::parts_finish::completion_block(&split.pool, &split.parent)
            .await
            .unwrap()
            .is_none()
    );

    commit(&tree, "b.txt", "second\n");
    assert!(
        ferryx_hub::supervisor::parts_finish::completion_block(&split.pool, &split.parent)
            .await
            .unwrap()
            .is_some()
    );
}

#[tokio::test]
async fn unsplit_goal_without_commits_starts_no_review() {
    // The check holds without a commit of the goal's own: the repository already has the file.
    let split = Split::new("base.txt").await;
    split.parent_tree().await;
    split.settle_parent("run-1").await;
    let host = Arc::new(PassingReviewer::default());
    let answers = [ASSESS_COMPLETE, CONVERGED];
    let driver = split.driver(&answers, host.clone());

    let verified = driver.verify(&split.parent).await.unwrap();
    assert!(
        matches!(verified, Verification::Claimed { .. }),
        "{verified:?}"
    );
    assert!(host.requests.lock().unwrap().is_empty());
    assert!(
        ferryx_hub::supervisor::parts_finish::completion_block(&split.pool, &split.parent)
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn paired_host_goal_completes_without_review_and_reports_not_reviewed() {
    let split = Split::new("a.txt").await;
    let goal = goal_of(&split.pool, &split.parent).await.unwrap().unwrap();
    split.parent_tree().await;
    sqlx::query("UPDATE lane_owned_worktrees SET host_id = 'paired-host' WHERE lane_key = ?")
        .bind(&goal.lane_key)
        .execute(&split.pool)
        .await
        .unwrap();
    assert!(
        ferryx_hub::supervisor::parts_finish::completion_block(&split.pool, &split.parent)
            .await
            .unwrap()
            .is_none()
    );
    split.complete(&split.parent).await;
    assert!(report_settled(&split.pool, &split.rt, &split.parent)
        .await
        .unwrap());
    let report: String = sqlx::query_scalar("SELECT text FROM supervisor_app_transcript LIMIT 1")
        .fetch_one(&split.pool)
        .await
        .unwrap();
    assert!(
        report.contains("not reviewed") || report.contains("리뷰하지 않음"),
        "{report}"
    );
}

#[tokio::test]
async fn completing_a_part_starts_no_review() {
    let split = Split::new("a.txt").await;
    let child = split.part("part-a", 0, "a.txt").await;
    let child_goal = goal_of(&split.pool, &child).await.unwrap().unwrap();
    assert!(
        !ferryx_hub::supervisor::parts_finish::reviewable(&split.pool, &child_goal)
            .await
            .unwrap()
    );
    assert!(
        ferryx_hub::supervisor::parts_finish::completion_block(&split.pool, &child)
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn unsplit_goal_with_own_worktree_unchanged_reports_no_not_reviewed_note() {
    let split = Split::new("a.txt").await;
    split.parent_tree().await;
    split.complete(&split.parent).await;
    assert!(report_settled(&split.pool, &split.rt, &split.parent)
        .await
        .unwrap());
    let report: String = sqlx::query_scalar("SELECT text FROM supervisor_app_transcript LIMIT 1")
        .fetch_one(&split.pool)
        .await
        .unwrap();
    assert!(
        !report.contains("not reviewed") && !report.contains("리뷰하지 않음"),
        "{report}"
    );
}

#[tokio::test]
async fn unsplit_goal_with_uncommitted_changes_and_no_commits_reports_not_reviewed() {
    let split = Split::new("a.txt").await;
    let tree = split.parent_tree().await;
    std::fs::write(tree.join("untracked.txt"), "draft\n").unwrap();
    split.complete(&split.parent).await;
    assert!(report_settled(&split.pool, &split.rt, &split.parent)
        .await
        .unwrap());
    let report: String = sqlx::query_scalar("SELECT text FROM supervisor_app_transcript LIMIT 1")
        .fetch_one(&split.pool)
        .await
        .unwrap();
    assert!(
        report.contains("not reviewed") || report.contains("리뷰하지 않음"),
        "{report}"
    );
}

#[tokio::test]
async fn unsplit_goal_with_deleted_worktree_still_delivers_report() {
    let split = Split::new("a.txt").await;
    let tree = split.parent_tree().await;
    std::fs::remove_dir_all(&tree).unwrap();
    split.complete(&split.parent).await;
    assert!(report_settled(&split.pool, &split.rt, &split.parent)
        .await
        .unwrap());
    let report: String = sqlx::query_scalar("SELECT text FROM supervisor_app_transcript LIMIT 1")
        .fetch_one(&split.pool)
        .await
        .unwrap();
    assert!(
        !report.contains("not reviewed") && !report.contains("리뷰하지 않음"),
        "{report}"
    );
}
