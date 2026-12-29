//! Delivery of completed goals against real repositories. The clock is passed in, a review's
//! end is awaited on the goal-change channel, and a restart is a new [`Driver`].
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration as StdDuration;

use async_trait::async_trait;
use chrono::{DateTime, Duration, Utc};
use tokio::sync::mpsc;
use tokio::time::timeout;

use super::completion::{close_claims, git, ASSESS_COMPLETE, HOST};
use super::finish::{commit, verify_after_review, PassingReviewer, Split};
use ferryx_hub::agent_control::{FixedLauncher, RecordingControl};
use ferryx_hub::error::Result;
use ferryx_hub::goals::contract::contract_of;
use ferryx_hub::goals::evidence::{unpinned_verifiers, VERIFIER_UNPINNED};
use ferryx_hub::supervisor::autonomy_rules::{set_rule, Action, Decision};
use ferryx_hub::supervisor::completion::Verification;
use ferryx_hub::supervisor::delivery_driver::{approve, decline, retry, Driver};
use ferryx_hub::supervisor::delivery_report::status_line;
use ferryx_hub::supervisor::dispatcher::Dispatcher;
use ferryx_hub::supervisor::goal_delivery::{self, DeliveryRecord, Mode, State};
use ferryx_hub::supervisor::goal_of;
use ferryx_hub::supervisor::goal_report::report_settled;
use ferryx_hub::supervisor::orchestration::{AgentHost, HarnessInfo, RunEnd, RunEvent, RunRequest};
use ferryx_hub::supervisor::orchestration_view::{apply, view, OwnerChange};
use ferryx_hub::supervisor::owner_commands;
use ferryx_hub::supervisor::run_queue::{run_failed_for_good, RunQueue};
use ferryx_hub::supervisor::RunState;

const DEADLINE: StdDuration = StdDuration::from_secs(10);
const CONVERGED: &str =
    r#"{"requirements":[{"req_id":"r1","met":true,"evidence_refs":["sig:req:r1"]}]}"#;

fn check(file: &str) -> String {
    serde_json::json!([{
        "kind": "command",
        "argv": ["git", "cat-file", "-e", format!("HEAD:{file}")],
    }])
    .to_string()
}

fn driver(split: &Split, host: &Arc<PassingReviewer>) -> Driver {
    Driver::new(
        split.pool.clone(),
        Arc::clone(&split.rt),
        Some(split.workers(host.clone())),
    )
}

async fn rule(split: &Split, action: Action, decision: Decision) {
    set_rule(&split.pool, "", action, decision).await.unwrap();
}

/// Completes `goal_id` and stores the row the completion would have stored.
async fn queue(split: &Split, goal_id: &str, mode: Mode) -> String {
    split.complete(goal_id).await;
    let head = git(&split.tree_of(goal_id).await, &["rev-parse", "HEAD"]);
    let mut conn = split.pool.acquire().await.unwrap();
    goal_delivery::insert_delivery_in(&mut conn, goal_id, mode, &head)
        .await
        .unwrap();
    head
}

/// A goal allowed to merge, with one commit adding `a.txt`, waiting for delivery.
async fn ready(mode: Mode) -> (Split, PathBuf, String) {
    let split = Split::new("a.txt").await;
    let tree = split.parent_tree().await;
    commit(&tree, "a.txt", "goal\n");
    rule(&split, Action::Merge, Decision::Allow).await;
    let head = queue(&split, &split.parent, mode).await;
    (split, tree, head)
}

async fn row(split: &Split, goal_id: &str) -> DeliveryRecord {
    goal_delivery::get_delivery(&split.pool, goal_id)
        .await
        .unwrap()
        .unwrap()
}

async fn count(split: &Split, sql: &str) -> i64 {
    sqlx::query_scalar(sql)
        .fetch_one(&split.pool)
        .await
        .unwrap()
}

/// Passes until no pass starts another review.
async fn drive(split: &Split, driver: &mut Driver, now: DateTime<Utc>) {
    const RUNS: &str = "SELECT COUNT(*) FROM supervisor_goal_runs";
    const RUNNING: &str = "SELECT COUNT(*) FROM supervisor_goal_runs WHERE state = 'running'";
    let mut changes = split.rt.changes().subscribe();
    loop {
        let before = count(split, RUNS).await;
        driver.pass(now).await.unwrap();
        timeout(DEADLINE, async {
            while count(split, RUNNING).await > 0 {
                let _ = changes.recv().await;
            }
        })
        .await
        .unwrap();
        if count(split, RUNS).await == before {
            break;
        }
    }
}

async fn set_row(split: &Split, state: &str, head: &str) {
    sqlx::query(
        "UPDATE supervisor_deliveries
            SET state = ?, head = ?2, checked_head = ?2, target = 'main'
          WHERE goal_id = ?3",
    )
    .bind(state)
    .bind(head)
    .bind(&split.parent)
    .execute(&split.pool)
    .await
    .unwrap();
}

/// The receipt of a passed first-round review of `head`.
async fn receipt(split: &Split, head: &str) {
    let goal = goal_of(&split.pool, &split.parent).await.unwrap().unwrap();
    sqlx::query(
        "INSERT INTO supervisor_goal_runs(run_id, goal_id, attempt, harness_id, state,
                created_at) VALUES(?, ?, 1, 'other', 'succeeded', '2026-12-26T00:00:00Z')",
    )
    .bind(format!(
        "review:{}:r{}:{head}:1",
        goal.goal_id, goal.revision
    ))
    .bind(&goal.goal_id)
    .execute(&split.pool)
    .await
    .unwrap();
}

fn add_origin(split: &Split) -> PathBuf {
    let origin = split.repo.parent().unwrap().join("origin.git");
    std::fs::create_dir_all(&origin).unwrap();
    git(&origin, &["init", "-q", "--bare", "-b", "main"]);
    git(
        &split.repo,
        &["remote", "add", "origin", origin.to_str().unwrap()],
    );
    git(&split.repo, &["push", "-q", "-u", "origin", "main"]);
    origin
}

fn main_of(repo: &Path) -> String {
    git(repo, &["rev-parse", "main"])
}

#[tokio::test]
async fn completing_a_goal_through_the_completion_path_stores_the_row_and_lands() {
    let split = Split::new("a.txt").await;
    let tree = split.parent_tree().await;
    commit(&tree, "a.txt", "goal\n");
    rule(&split, Action::Merge, Decision::Allow).await;
    split.settle_parent("run-1").await;
    let host = Arc::new(PassingReviewer::default());
    let answers = [ASSESS_COMPLETE, CONVERGED].repeat(2);
    let completion = split.driver(&answers, host.clone());
    let verified = verify_after_review(&split, &completion).await;
    assert!(
        matches!(verified, Verification::Claimed { .. }),
        "{verified:?}"
    );
    close_claims(&split.pool).await;

    let head = git(&tree, &["rev-parse", "HEAD"]);
    let stored = row(&split, &split.parent).await;
    assert_eq!(
        (stored.state, stored.mode, stored.head.as_deref()),
        (State::Pending, Mode::Local, Some(head.as_str()))
    );

    drive(&split, &mut driver(&split, &host), Utc::now()).await;
    assert_eq!(row(&split, &split.parent).await.state, State::Delivered);
    assert_eq!(main_of(&split.repo), head);
    assert!(!tree.exists(), "the delivered worktree is removed");
}

/// What the agent program leaves in its working folder: a clone cache that ignores itself.
/// A file beside the worktree that a link in its `node_modules` points at.
#[cfg(unix)]
fn linked_target(tree: &Path) -> PathBuf {
    tree.parent().unwrap().join("linked-target")
}

fn agent_cache(tree: &Path) {
    let cache = tree.join(".omo").join("git");
    std::fs::create_dir_all(cache.join("clone")).unwrap();
    std::fs::write(cache.join(".gitignore"), "*\n!.gitignore\n").unwrap();
    std::fs::write(cache.join("clone").join("HEAD"), "ref\n").unwrap();
    let npm = tree.join(".omo").join("npm");
    let modules = npm.join("node_modules");
    std::fs::create_dir_all(modules.join("pkg")).unwrap();
    std::fs::create_dir_all(modules.join(".bin")).unwrap();
    std::fs::write(npm.join(".gitignore"), "*\n!.gitignore\n").unwrap();
    std::fs::write(npm.join("package.json"), "{}\n").unwrap();
    std::fs::write(modules.join("pkg").join("cli.js"), "\n").unwrap();
    // Points out of the tree: removing the link must leave its target.
    #[cfg(unix)]
    {
        let outside = linked_target(tree);
        std::fs::write(&outside, "kept\n").unwrap();
        std::os::unix::fs::symlink(&outside, modules.join(".bin").join("pkg")).unwrap();
    }
}

#[tokio::test]
async fn the_agent_cache_neither_holds_a_goal_nor_keeps_its_delivered_tree() {
    let split = Split::new("a.txt").await;
    let tree = split.parent_tree().await;
    commit(&tree, "a.txt", "goal\n");
    agent_cache(&tree);
    rule(&split, Action::Merge, Decision::Allow).await;
    split.settle_parent("run-1").await;
    let host = Arc::new(PassingReviewer::default());
    let answers = [ASSESS_COMPLETE, CONVERGED].repeat(2);
    let completion = split.driver(&answers, host.clone());
    let verified = verify_after_review(&split, &completion).await;
    assert!(
        matches!(verified, Verification::Claimed { .. }),
        "{verified:?}"
    );
    close_claims(&split.pool).await;

    drive(&split, &mut driver(&split, &host), Utc::now()).await;
    let stored = row(&split, &split.parent).await;
    assert_eq!(stored.state, State::Delivered);
    assert_eq!(stored.reason_code, None);
    assert!(!tree.exists(), "the delivered worktree is removed");
    #[cfg(unix)]
    assert!(linked_target(&tree).exists(), "the link was followed");
}

#[tokio::test]
async fn files_beside_the_agent_cache_still_hold_the_goal_and_are_the_ones_named() {
    let split = Split::new("a.txt").await;
    let tree = split.parent_tree().await;
    commit(&tree, "a.txt", "goal\n");
    agent_cache(&tree);
    std::fs::write(tree.join(".omo").join("plan.md"), "plan\n").unwrap();
    std::fs::write(tree.join("notes.txt"), "mine\n").unwrap();
    split.settle_parent("run-1").await;
    let host = Arc::new(PassingReviewer::default());
    let answers = [ASSESS_COMPLETE, CONVERGED].repeat(2);
    let verdict = split
        .driver(&answers, host)
        .verify(&split.parent)
        .await
        .unwrap();
    assert!(
        matches!(verdict, Verification::Corrective { .. }),
        "{verdict:?}"
    );
    let instruction: String = sqlx::query_scalar(
        "SELECT instruction FROM supervisor_dispatches
          WHERE goal_id = ? AND instr(instruction, 'uncommitted changes') > 0",
    )
    .bind(&split.parent)
    .fetch_one(&split.pool)
    .await
    .unwrap();
    assert!(instruction.contains(".omo/plan.md"), "{instruction}");
    assert!(instruction.contains("notes.txt"), "{instruction}");
    assert!(!instruction.contains(".omo/git"), "{instruction}");
    assert!(!instruction.contains(".omo/npm"), "{instruction}");
}

#[tokio::test]
async fn two_goals_finish_together_and_the_second_is_checked_and_reviewed_again() {
    let split = Split::new("a.txt").await;
    let second = split.admit("second", &check("base.txt")).await;
    let first_tree = split.parent_tree().await;
    let second_tree = split.tree_of(&second).await;
    commit(&first_tree, "a.txt", "first\n");
    commit(&second_tree, "b.txt", "second\n");
    rule(&split, Action::Merge, Decision::Allow).await;
    queue(&split, &split.parent, Mode::Local).await;
    let second_head = queue(&split, &second, Mode::Local).await;
    sqlx::query(
        "UPDATE supervisor_deliveries SET created_at = '2999-01-01T00:00:00Z'
          WHERE goal_id = ?",
    )
    .bind(&second)
    .execute(&split.pool)
    .await
    .unwrap();
    std::fs::write(split.repo.join("base.txt"), "owner's edit\n").unwrap();

    let host = Arc::new(PassingReviewer::default());
    drive(&split, &mut driver(&split, &host), Utc::now()).await;

    assert_eq!(row(&split, &split.parent).await.state, State::Delivered);
    let landed = row(&split, &second).await;
    assert_eq!(landed.state, State::Delivered);
    assert_ne!(landed.checked_head.as_deref(), Some(second_head.as_str()));
    assert_eq!(Some(main_of(&split.repo)), landed.checked_head);
    git(&split.repo, &["cat-file", "-e", "main:a.txt"]);
    git(&split.repo, &["cat-file", "-e", "main:b.txt"]);
    assert_eq!(host.requests.lock().unwrap().len(), 2);
    {
        let requests = host.requests.lock().unwrap();
        assert!(requests[1].prompt.contains("..."));
        assert!(!requests[0].prompt.contains("Ferryx itself merged"));
        let merge = landed.checked_head.as_deref().unwrap();
        let told = format!("in merge commit {merge},");
        assert!(requests[1].prompt.contains(&told), "{}", requests[1].prompt);
    }
    assert_eq!(
        std::fs::read_to_string(split.repo.join("base.txt")).unwrap(),
        "owner's edit\n"
    );
}

#[tokio::test]
async fn only_the_hubs_own_merge_is_excused_and_is_remembered_across_a_crash() {
    for hub_made_it in [true, false] {
        let (split, tree, head) = ready(Mode::Local).await;
        commit(&split.repo, "c.txt", "other goal\n");
        git(&tree, &["merge", "--no-edit", "main"]);
        let merge = git(&tree, &["rev-parse", "HEAD"]);
        if hub_made_it {
            // What a hub that stopped between its merge and the record of it leaves.
            sqlx::query(
                "UPDATE supervisor_deliveries SET state = 'syncing', sync_from = ?
                  WHERE goal_id = ?",
            )
            .bind(&head)
            .bind(&split.parent)
            .execute(&split.pool)
            .await
            .unwrap();
        }
        let host = Arc::new(PassingReviewer::default());
        drive(&split, &mut driver(&split, &host), Utc::now()).await;

        let requests = host.requests.lock().unwrap();
        let prompt = &requests[0].prompt;
        let told = format!("in merge commit {merge},");
        assert_eq!(prompt.contains(&told), hub_made_it, "{prompt}");
    }
}

#[tokio::test]
async fn a_restart_after_every_state_lands_exactly_once() {
    for state in [
        "pending",
        "syncing",
        "checking",
        "reviewing",
        "landing",
        "landed",
    ] {
        let (split, _, head) = ready(Mode::Local).await;
        let stored = if state == "landed" { "landing" } else { state };
        set_row(&split, stored, &head).await;
        if stored == "landing" {
            receipt(&split, &head).await;
        }
        if state == "landed" {
            git(&split.repo, &["merge", "-q", "--ff-only", &head]);
        }
        let host = Arc::new(PassingReviewer::default());
        drive(&split, &mut driver(&split, &host), Utc::now()).await;
        drive(&split, &mut driver(&split, &host), Utc::now()).await;

        assert_eq!(
            row(&split, &split.parent).await.state,
            State::Delivered,
            "{state}"
        );
        assert_eq!(
            git(&split.repo, &["rev-list", "--count", "main"]),
            "2",
            "{state}"
        );
    }
}

#[tokio::test]
async fn a_question_survives_a_restart_and_yes_lands_while_deny_and_no_do_not() {
    let split = Split::new("a.txt").await;
    commit(&split.parent_tree().await, "a.txt", "goal\n");
    let head = queue(&split, &split.parent, Mode::Local).await;
    let base = main_of(&split.repo);
    let host = Arc::new(PassingReviewer::default());
    drive(&split, &mut driver(&split, &host), Utc::now()).await;
    drive(&split, &mut driver(&split, &host), Utc::now()).await;
    assert_eq!(row(&split, &split.parent).await.state, State::Asking);
    assert_eq!(
        count(&split, "SELECT COUNT(*) FROM supervisor_app_transcript").await,
        1
    );
    assert_eq!(main_of(&split.repo), base);

    assert!(approve(&split.pool, &split.rt, &split.parent)
        .await
        .unwrap());
    drive(&split, &mut driver(&split, &host), Utc::now()).await;
    assert_eq!(row(&split, &split.parent).await.state, State::Delivered);
    assert_eq!(main_of(&split.repo), head);

    for denied in [true, false] {
        let split = Split::new("a.txt").await;
        let tree = split.parent_tree().await;
        commit(&tree, "a.txt", "goal\n");
        if denied {
            rule(&split, Action::Merge, Decision::Deny).await;
        }
        queue(&split, &split.parent, Mode::Local).await;
        let base = main_of(&split.repo);
        drive(&split, &mut driver(&split, &host), Utc::now()).await;
        if !denied {
            assert!(decline(&split.pool, &split.rt, &split.parent)
                .await
                .unwrap());
        }
        assert_eq!(row(&split, &split.parent).await.state, State::Declined);
        assert_eq!(main_of(&split.repo), base);
        assert!(tree.exists(), "a declined tree is kept");
    }
}

#[tokio::test]
async fn a_foreign_base_or_missing_start_commit_is_not_landed() {
    for missing in [false, true] {
        let (split, _, _) = ready(Mode::Local).await;
        git(&split.repo, &["checkout", "-q", "-b", "feature-x"]);
        commit(&split.repo, "x.txt", "x\n");
        let foreign = git(&split.repo, &["rev-parse", "HEAD"]);
        git(&split.repo, &["checkout", "-q", "main"]);
        sqlx::query("UPDATE lane_owned_worktrees SET start_commit = ?")
            .bind((!missing).then_some(&foreign))
            .execute(&split.pool)
            .await
            .unwrap();
        let base = main_of(&split.repo);

        let host = Arc::new(PassingReviewer::default());
        drive(&split, &mut driver(&split, &host), Utc::now()).await;

        let stored = row(&split, &split.parent).await;
        assert_eq!(stored.state, State::NeedsOwner);
        let expected = if missing {
            "no_start_commit"
        } else {
            "foreign_base"
        };
        assert_eq!(stored.reason_code.as_deref(), Some(expected));
        assert_eq!(main_of(&split.repo), base);
    }
}

#[tokio::test]
async fn a_head_changed_after_review_is_not_landed() {
    let (split, tree, head) = ready(Mode::Local).await;
    set_row(&split, "landing", &head).await;
    receipt(&split, &head).await;
    commit(&tree, "late.txt", "late\n");
    let base = main_of(&split.repo);

    Driver::new(split.pool.clone(), Arc::clone(&split.rt), None)
        .pass(Utc::now())
        .await
        .unwrap();

    let stored = row(&split, &split.parent).await;
    assert_eq!(stored.state, State::NeedsOwner);
    assert_eq!(stored.reason_code.as_deref(), Some("review_unavailable"));
    assert_eq!(main_of(&split.repo), base);
}

#[tokio::test]
async fn the_fifth_move_ends_in_needs_owner() {
    let (split, _, head) = ready(Mode::Local).await;
    set_row(&split, "landing", &head).await;
    receipt(&split, &head).await;
    sqlx::query("UPDATE supervisor_deliveries SET moved_count = 4")
        .execute(&split.pool)
        .await
        .unwrap();
    commit(&split.repo, "c.txt", "moved\n");

    let host = Arc::new(PassingReviewer::default());
    drive(&split, &mut driver(&split, &host), Utc::now()).await;

    let stored = row(&split, &split.parent).await;
    assert_eq!(stored.state, State::NeedsOwner);
    assert_eq!(stored.reason_code.as_deref(), Some("moved_limit"));
    assert_eq!(stored.moved_count, 5);
}

#[tokio::test]
async fn a_conflict_starts_one_repair_goal_even_after_a_crash_in_submission() {
    let (split, _, _) = ready(Mode::Local).await;
    commit(&split.repo, "a.txt", "owner\n");
    let host = Arc::new(PassingReviewer::default());
    drive(&split, &mut driver(&split, &host), Utc::now()).await;
    let first = row(&split, &split.parent).await;
    assert_eq!(first.state, State::Repairing);
    let body = first.repair_body.unwrap();
    assert!(body.contains("Ferryx started this merge"), "{body}");
    let repair_id = first.repair_goal_id.unwrap();

    sqlx::query("UPDATE supervisor_deliveries SET repair_goal_id = NULL")
        .execute(&split.pool)
        .await
        .unwrap();
    drive(&split, &mut driver(&split, &host), Utc::now()).await;

    let again = row(&split, &split.parent).await;
    assert_eq!(again.repair_goal_id.as_deref(), Some(repair_id.as_str()));
    assert_eq!(again.repairs, 1);
    assert_eq!(
        count(
            &split,
            "SELECT COUNT(*) FROM supervisor_requests
              WHERE source_message_id LIKE 'system:delivery:%'"
        )
        .await,
        1
    );
}

#[tokio::test]
async fn an_unfinished_resolved_merge_is_a_repair_that_may_commit_it() {
    let (split, tree, _) = ready(Mode::Local).await;
    commit(&split.repo, "c.txt", "other goal\n");
    git(&tree, &["merge", "--no-commit", "--no-ff", "main"]);
    let host = Arc::new(PassingReviewer::default());
    drive(&split, &mut driver(&split, &host), Utc::now()).await;

    let body = row(&split, &split.parent).await.repair_body.unwrap();
    assert!(body.contains("left unfinished"), "{body}");
    assert!(body.contains("Ferryx started this merge"), "{body}");
}

/// A reviewer that answers when the test says so.
struct HeldReviewer {
    asked: mpsc::UnboundedSender<mpsc::Sender<RunEvent>>,
}

#[async_trait]
impl AgentHost for HeldReviewer {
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
    async fn run(&self, _: RunRequest) -> Result<mpsc::Receiver<RunEvent>> {
        let (events, receiver) = mpsc::channel(1);
        self.asked.send(events).unwrap();
        Ok(receiver)
    }
    async fn steer(&self, _: &str, _: &str) -> Result<()> {
        Ok(())
    }
    async fn answer(&self, _: &str, _: &str, _: serde_json::Value) -> Result<()> {
        Ok(())
    }
    async fn stop(&self, _: &str) -> Result<()> {
        Ok(())
    }
    async fn close(&self, _: &str) -> Result<()> {
        Ok(())
    }
}

fn held(split: &Split) -> (Driver, mpsc::UnboundedReceiver<mpsc::Sender<RunEvent>>) {
    let (asked, requests) = mpsc::unbounded_channel();
    let driver = Driver::new(
        split.pool.clone(),
        Arc::clone(&split.rt),
        Some(split.workers(Arc::new(HeldReviewer { asked }))),
    );
    (driver, requests)
}

/// Passes the held review and waits until its end is recorded.
async fn answer_pass(split: &Split, review: mpsc::Sender<RunEvent>) {
    const ENDED: &str = "SELECT COUNT(*) FROM supervisor_goal_runs WHERE state = 'succeeded'";
    let before = count(split, ENDED).await;
    let mut changes = split.rt.changes().subscribe();
    review
        .send(RunEvent::Ended(RunEnd::Succeeded {
            response: r#"{"pass":true}"#.into(),
        }))
        .await
        .unwrap();
    timeout(DEADLINE, async {
        while count(split, ENDED).await == before {
            let _ = changes.recv().await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn a_push_that_fails_after_landing_is_retried_without_reviewing_again() {
    let (split, _, head) = ready(Mode::LocalPush).await;
    let origin = add_origin(&split);
    let away = origin.with_extension("away");
    let (mut driver, mut requests) = held(&split);
    let start = Utc::now();
    driver.pass(start).await.unwrap();
    let review = timeout(DEADLINE, requests.recv()).await.unwrap().unwrap();
    std::fs::rename(&origin, &away).unwrap();
    answer_pass(&split, review).await;
    driver.pass(start).await.unwrap();
    assert_eq!(main_of(&split.repo), head);
    assert_eq!(row(&split, &split.parent).await.state, State::Landing);

    std::fs::rename(&away, &origin).unwrap();
    driver.pass(start + Duration::seconds(3600)).await.unwrap();

    assert_eq!(row(&split, &split.parent).await.state, State::Delivered);
    assert_eq!(main_of(&origin), head);
    assert!(requests.try_recv().is_err(), "nothing was reviewed again");
}

#[tokio::test]
async fn a_restart_after_landing_keeps_the_stored_pass() {
    let (split, _, head) = ready(Mode::Local).await;
    let base = main_of(&split.repo);
    set_row(&split, "landing", &head).await;
    receipt(&split, &head).await;
    let diff = format!("{base} {head}");
    sqlx::query("UPDATE supervisor_deliveries SET review_asked = ?1, review_passed = ?1")
        .bind(diff)
        .execute(&split.pool)
        .await
        .unwrap();
    git(&split.repo, &["merge", "-q", "--ff-only", &head]);

    let host = Arc::new(PassingReviewer::default());
    drive(&split, &mut driver(&split, &host), Utc::now()).await;

    assert_eq!(row(&split, &split.parent).await.state, State::Delivered);
    assert!(host.requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_review_of_an_older_base_does_not_pass_the_new_diff() {
    let (split, tree, first) = ready(Mode::Local).await;
    commit(&tree, "b.txt", "more\n");
    let (mut driver, mut requests) = held(&split);
    driver.pass(Utc::now()).await.unwrap();
    let old = timeout(DEADLINE, requests.recv()).await.unwrap().unwrap();

    git(&split.repo, &["merge", "-q", "--ff-only", &first]);
    driver.pass(Utc::now()).await.unwrap();
    let new = timeout(DEADLINE, requests.recv()).await.unwrap().unwrap();
    answer_pass(&split, old).await;
    driver.pass(Utc::now()).await.unwrap();
    assert_eq!(row(&split, &split.parent).await.state, State::Reviewing);

    answer_pass(&split, new).await;
    driver.pass(Utc::now()).await.unwrap();
    assert_eq!(row(&split, &split.parent).await.state, State::Delivered);
}

/// A harness whose every run fails.
struct BrokenHost;

#[async_trait]
impl AgentHost for BrokenHost {
    async fn harnesses(&self) -> Result<Vec<HarnessInfo>> {
        Ok(vec![HarnessInfo {
            id: "broken".into(),
            available: true,
            ..HarnessInfo::default()
        }])
    }
    async fn run(&self, _: RunRequest) -> Result<mpsc::Receiver<RunEvent>> {
        let (events, receiver) = mpsc::channel(2);
        for event in [
            RunEvent::Started {
                thread: uuid::Uuid::new_v4().to_string(),
            },
            RunEvent::Ended(RunEnd::Failed {
                code: "E_BOOM".into(),
                message: "it broke".into(),
            }),
        ] {
            events.try_send(event).unwrap();
        }
        Ok(receiver)
    }
    async fn steer(&self, _: &str, _: &str) -> Result<()> {
        Ok(())
    }
    async fn answer(&self, _: &str, _: &str, _: serde_json::Value) -> Result<()> {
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
async fn a_repair_goal_checks_the_admitted_script_of_the_goal_it_repairs() {
    let split = Split::new("a.txt").await;
    commit(&split.repo, "check.sh", "test -f a.txt\n");
    let goal = split.admit("scripted", "check.sh exits 0").await;
    let tree = split.tree_of(&goal).await;
    commit(&tree, "a.txt", "goal\n");
    rule(&split, Action::Merge, Decision::Allow).await;
    queue(&split, &goal, Mode::Local).await;
    commit(&split.repo, "a.txt", "owner\n");
    let host = Arc::new(PassingReviewer::default());
    drive(&split, &mut driver(&split, &host), Utc::now()).await;
    let repair_id = row(&split, &goal).await.repair_goal_id.unwrap();
    // As the repair worker: resolve the conflict the sync left, rewrite the script and conclude
    // the merge in one commit. Only the admitted script passes.
    std::fs::write(tree.join("a.txt"), "owner and goal\n").unwrap();
    git(&tree, &["add", "--", "a.txt"]);
    commit(&tree, "check.sh", "exit 1\n");

    split.settle(&repair_id, "run-repair").await;
    let answers = [ASSESS_COMPLETE, CONVERGED].repeat(3);
    let verdict = split
        .driver(&answers, host)
        .verify(&repair_id)
        .await
        .unwrap();
    assert!(
        matches!(verdict, Verification::Claimed { .. }),
        "{verdict:?}"
    );

    // The same folder alone gives a lane no admitted revision.
    let other = split.admit("unrelated", "check.sh exits 0").await;
    let lane = goal_of(&split.pool, &other)
        .await
        .unwrap()
        .unwrap()
        .lane_key;
    sqlx::query("UPDATE lanes SET cwd = ? WHERE key = ?")
        .bind(tree.to_string_lossy().into_owned())
        .bind(&lane)
        .execute(&split.pool)
        .await
        .unwrap();
    let contract = contract_of(&split.pool, &lane).await.unwrap().unwrap();
    let unpinned = unpinned_verifiers(&split.pool, &lane, None, &contract.requirements)
        .await
        .unwrap();
    assert!(
        unpinned.len() == 1 && unpinned[0].starts_with(VERIFIER_UNPINNED),
        "{unpinned:?}"
    );
}

/// Runs the repair goal through the run queue until no harness is left to try.
async fn fail_repair(split: &Split, repair_id: &str) {
    let (ended_tx, mut ended) = mpsc::unbounded_channel();
    let workers = split.workers(Arc::new(BrokenHost));
    let mut queue = RunQueue::new(
        split.pool.clone(),
        Arc::clone(&split.rt),
        Arc::clone(&workers.host),
    )
    .with_panes(workers.launcher().expect("the split's panes"));
    queue.ended = Some(ended_tx);
    let dispatcher = Dispatcher::new(
        split.pool.clone(),
        Arc::clone(&split.rt),
        Arc::new(RecordingControl::observing()),
        Arc::new(FixedLauncher::new("never-launched")),
        HOST,
    )
    .with_run_queue(queue);
    // One harness is tried twice.
    for _ in 0..2 {
        dispatcher.drain().await;
        timeout(DEADLINE, ended.recv()).await.unwrap().unwrap();
    }
    let held = goal_of(&split.pool, repair_id).await.unwrap().unwrap();
    assert!(
        run_failed_for_good(held.run_state, held.state_detail.as_deref()),
        "{held:?}"
    );
}

#[tokio::test]
async fn a_failed_final_write_keeps_the_cause_of_the_failed_repair() {
    let (split, _, _) = ready(Mode::Local).await;
    commit(&split.repo, "a.txt", "owner\n");
    let host = Arc::new(PassingReviewer::default());
    drive(&split, &mut driver(&split, &host), Utc::now()).await;
    let repair_id = row(&split, &split.parent).await.repair_goal_id.unwrap();
    fail_repair(&split, &repair_id).await;
    sqlx::query(
        "CREATE TRIGGER no_needs_owner BEFORE UPDATE ON supervisor_deliveries
          WHEN NEW.state = 'needs_owner' BEGIN SELECT RAISE(ABORT, 'disk gone'); END",
    )
    .execute(&split.pool)
    .await
    .unwrap();

    drive(&split, &mut driver(&split, &host), Utc::now()).await;

    let kept = row(&split, &split.parent).await;
    assert_eq!(kept.state, State::Repairing);
    assert_eq!(kept.transient_errors, 1);
    assert_eq!(kept.reason_code.as_deref(), Some("repair_failed"));
    let reason = kept.reason.unwrap();
    assert!(!reason.contains("disk gone"), "{reason}");

    sqlx::query("DROP TRIGGER no_needs_owner")
        .execute(&split.pool)
        .await
        .unwrap();
    let later = Utc::now() + Duration::hours(1);
    drive(&split, &mut driver(&split, &host), later).await;
    let asked = row(&split, &split.parent).await;
    assert_eq!(asked.state, State::NeedsOwner);
    assert_eq!(asked.reason, Some(reason));
}

#[tokio::test]
async fn a_repair_goal_that_fails_for_good_needs_the_owner_and_retry_repairs_again() {
    let (split, _, _) = ready(Mode::Local).await;
    commit(&split.repo, "a.txt", "owner\n");
    let host = Arc::new(PassingReviewer::default());
    drive(&split, &mut driver(&split, &host), Utc::now()).await;
    let first = row(&split, &split.parent).await;
    assert_eq!(first.state, State::Repairing);
    let repair_id = first.repair_goal_id.unwrap();

    fail_repair(&split, &repair_id).await;
    drive(&split, &mut driver(&split, &host), Utc::now()).await;
    // One message about the failed repair: the delivery's own.
    let messages: Vec<String> = sqlx::query_scalar("SELECT text FROM supervisor_app_transcript")
        .fetch_all(&split.pool)
        .await
        .unwrap();
    assert_eq!(messages.len(), 1, "{messages:?}");

    let failed = row(&split, &split.parent).await;
    assert_eq!(failed.state, State::NeedsOwner);
    assert_eq!(failed.reason_code.as_deref(), Some("repair_failed"));
    let old = goal_of(&split.pool, &repair_id).await.unwrap().unwrap();
    assert_eq!(old.run_state, RunState::Cancelled);

    // What a crash between the cancel and the move leaves: the cause stored, still repairing.
    sqlx::query("UPDATE supervisor_deliveries SET state = 'repairing' WHERE goal_id = ?")
        .bind(&split.parent)
        .execute(&split.pool)
        .await
        .unwrap();
    drive(&split, &mut driver(&split, &host), Utc::now()).await;
    let recovered = row(&split, &split.parent).await;
    assert_eq!(recovered.state, State::NeedsOwner);
    assert_eq!(recovered.reason_code.as_deref(), Some("repair_failed"));
    assert_eq!(recovered.reason, failed.reason);

    assert!(retry(&split.pool, &split.rt, &split.parent).await.unwrap());
    drive(&split, &mut driver(&split, &host), Utc::now()).await;

    let again = row(&split, &split.parent).await;
    assert_eq!(again.state, State::Repairing);
    assert_ne!(again.repair_goal_id.unwrap(), repair_id);
    assert_eq!(
        count(
            &split,
            "SELECT COUNT(*) FROM supervisor_requests r
               JOIN supervisor_goals g ON g.goal_id = r.goal_id
              WHERE r.source_message_id LIKE 'system:delivery:%'
                AND g.run_state NOT IN ('completed', 'cancelled')"
        )
        .await,
        1
    );
}

#[tokio::test]
async fn a_refused_push_says_an_earlier_version_is_local_only_when_it_is_one() {
    let (split, _, head) = ready(Mode::LocalPush).await;
    for (merged, earlier) in [(head.as_str(), false), ("0000000", true)] {
        sqlx::query(
            "UPDATE supervisor_deliveries
                SET state = 'needs_owner', reason_code = 'push_rejected', reason = 'refused',
                    target = 'main', merged_commit = ?",
        )
        .bind(merged)
        .execute(&split.pool)
        .await
        .unwrap();
        let line = status_line(&row(&split, &split.parent).await);
        assert_eq!(
            line.contains("earlier version") || line.contains("이전 버전"),
            earlier,
            "{line}"
        );
    }
}

#[tokio::test]
async fn a_third_failure_needs_the_owner_and_retry_runs_the_checks_again() {
    let split = Split::new("wanted.txt").await;
    let second = split.admit("second", &check("base.txt")).await;
    let first_tree = split.parent_tree().await;
    commit(&first_tree, "a.txt", "first\n");
    commit(&split.tree_of(&second).await, "b.txt", "second\n");
    rule(&split, Action::Merge, Decision::Allow).await;
    queue(&split, &split.parent, Mode::Local).await;
    queue(&split, &second, Mode::Local).await;
    sqlx::query(
        "UPDATE supervisor_deliveries SET repairs = 2, created_at = '2000-01-01T00:00:00Z'
          WHERE goal_id = ?",
    )
    .bind(&split.parent)
    .execute(&split.pool)
    .await
    .unwrap();
    let host = Arc::new(PassingReviewer::default());
    drive(&split, &mut driver(&split, &host), Utc::now()).await;

    let failed = row(&split, &split.parent).await;
    assert_eq!(failed.state, State::NeedsOwner);
    assert_eq!(failed.reason_code.as_deref(), Some("check_failed"));
    assert_eq!(row(&split, &second).await.state, State::Delivered);

    commit(&first_tree, "wanted.txt", "now\n");
    assert!(retry(&split.pool, &split.rt, &split.parent).await.unwrap());
    let retried = row(&split, &split.parent).await;
    assert_eq!((retried.repairs, retried.review_round), (0, 2));
    drive(&split, &mut driver(&split, &host), Utc::now()).await;
    assert_eq!(row(&split, &split.parent).await.state, State::Delivered);
    git(&split.repo, &["cat-file", "-e", "main:wanted.txt"]);
}

#[tokio::test]
async fn one_broken_repository_does_not_block_another() {
    let (split, _, head) = ready(Mode::Local).await;
    let broken = split.admit("broken", &check("base.txt")).await;
    queue(&split, &broken, Mode::Local).await;
    sqlx::query(
        "UPDATE lane_owned_worktrees SET repo = '/nonexistent/repo', path = '/nonexistent/tree'
          WHERE lane_key = (SELECT lane_key FROM supervisor_goals WHERE goal_id = ?)",
    )
    .bind(&broken)
    .execute(&split.pool)
    .await
    .unwrap();
    sqlx::query(
        "UPDATE supervisor_deliveries SET created_at = '2000-01-01T00:00:00Z'
          WHERE goal_id = ?",
    )
    .bind(&broken)
    .execute(&split.pool)
    .await
    .unwrap();

    let host = Arc::new(PassingReviewer::default());
    drive(&split, &mut driver(&split, &host), Utc::now()).await;

    assert_eq!(row(&split, &split.parent).await.state, State::Delivered);
    assert_eq!(main_of(&split.repo), head);
    assert_eq!(row(&split, &broken).await.transient_errors, 1);
}

#[tokio::test]
async fn a_dirty_delivered_tree_is_kept_and_named() {
    let (split, tree, head) = ready(Mode::Local).await;
    // Written after the review, so only cleanup meets it.
    set_row(&split, "landing", &head).await;
    receipt(&split, &head).await;
    std::fs::write(tree.join("notes.txt"), "mine\n").unwrap();

    let host = Arc::new(PassingReviewer::default());
    drive(&split, &mut driver(&split, &host), Utc::now()).await;

    let stored = row(&split, &split.parent).await;
    assert_eq!(stored.state, State::Delivered);
    assert_eq!(stored.reason_code.as_deref(), Some("worktree_kept"));
    assert!(stored.reason.unwrap().contains("notes.txt"));
    assert!(tree.join("notes.txt").exists());
}

#[tokio::test]
async fn a_hub_that_loses_the_lease_during_checks_does_not_land() {
    let split = Split::new("a.txt").await;
    let marker = split.repo.parent().unwrap().join("checked");
    let check = serde_json::json!([{ "kind": "command", "argv": ["git", "init", "-q", marker] }]);
    let goal = split.admit("slow checks", &check.to_string()).await;
    let tree = split.tree_of(&goal).await;
    commit(&tree, "c.txt", "goal\n");
    rule(&split, Action::Merge, Decision::Allow).await;
    queue(&split, &goal, Mode::Local).await;
    let base = main_of(&split.repo);
    let host = Arc::new(PassingReviewer::default());
    let seen = marker.clone();
    let gate: ferryx_hub::holder::HolderGate = Arc::new(move || !seen.exists());
    let mut held = driver(&split, &host);

    ferryx_hub::holder::scope(gate, held.pass(Utc::now()))
        .await
        .unwrap();

    assert!(marker.exists(), "the checks ran");
    let stored = row(&split, &goal).await;
    assert_eq!((stored.state.is_open(), stored.transient_errors), (true, 0));
    assert_eq!(main_of(&split.repo), base);
    drive(&split, &mut held, Utc::now()).await;
    assert_eq!(row(&split, &goal).await.state, State::Delivered);
}

#[tokio::test]
async fn a_later_deny_stops_the_push_and_says_the_landed_change_was_not_pushed() {
    let (split, _, head) = ready(Mode::LocalPush).await;
    let origin = add_origin(&split);
    let base = main_of(&origin);
    set_row(&split, "landing", &head).await;
    receipt(&split, &head).await;
    git(&split.repo, &["merge", "-q", "--ff-only", &head]);
    rule(&split, Action::Merge, Decision::Deny).await;

    Driver::new(split.pool.clone(), Arc::clone(&split.rt), None)
        .pass(Utc::now())
        .await
        .unwrap();

    let stored = row(&split, &split.parent).await;
    assert_eq!(stored.state, State::Delivered);
    assert_eq!(stored.reason_code.as_deref(), Some("landed_not_pushed"));
    assert_eq!(main_of(&origin), base);
    let line = status_line(&stored);
    assert!(
        line.contains("not pushed") || line.contains("push하지 않았습니다"),
        "{line}"
    );
}

#[tokio::test]
async fn a_deny_after_a_moved_push_says_local_main_holds_the_earlier_version() {
    let (split, tree, first) = ready(Mode::LocalPush).await;
    let origin = add_origin(&split);
    set_row(&split, "landing", &first).await;
    receipt(&split, &first).await;
    let other = split.repo.parent().unwrap().join("other");
    git(
        split.repo.parent().unwrap(),
        &["clone", "-q", origin.to_str().unwrap(), "other"],
    );
    commit(&other, "theirs.txt", "theirs\n");
    git(&other, &["push", "-q", "origin", "main"]);
    let theirs = main_of(&origin);
    let host = Arc::new(PassingReviewer::default());
    let mut driver = driver(&split, &host);

    // Lands the first head, is refused the push, syncs and waits for the new head's review.
    driver.pass(Utc::now()).await.unwrap();
    assert_eq!(main_of(&split.repo), first);
    rule(&split, Action::Merge, Decision::Deny).await;
    // The first call waits out the review that is already running, the second acts on it.
    drive(&split, &mut driver, Utc::now()).await;
    drive(&split, &mut driver, Utc::now()).await;

    let stored = row(&split, &split.parent).await;
    assert_eq!(stored.state, State::Delivered);
    assert_eq!(stored.reason_code.as_deref(), Some("landed_not_pushed"));
    assert_eq!(stored.merged_commit, Some(first.clone()));
    assert_ne!(stored.head, Some(first.clone()));
    assert_eq!(main_of(&split.repo), first);
    assert_eq!(main_of(&origin), theirs);
    assert!(tree.exists(), "the newer head is only in this tree");
    let line = status_line(&stored);
    assert!(
        line.contains("earlier version") || line.contains("이전 버전"),
        "{line}"
    );
}

#[tokio::test]
async fn an_untracked_file_is_repaired_before_the_checks() {
    let (split, tree, _) = ready(Mode::Local).await;
    std::fs::write(tree.join("forgot.txt"), "needed\n").unwrap();
    let base = main_of(&split.repo);
    let host = Arc::new(PassingReviewer::default());

    drive(&split, &mut driver(&split, &host), Utc::now()).await;

    let stored = row(&split, &split.parent).await;
    assert_eq!(stored.state, State::Repairing);
    assert_eq!(stored.reason_code.as_deref(), Some("uncommitted_changes"));
    assert!(stored.repair_body.unwrap().contains("forgot.txt"));
    assert_eq!(main_of(&split.repo), base);
}

#[tokio::test]
async fn an_ignored_file_keeps_the_tree_and_an_ignored_folder_does_not() {
    for keep in [true, false] {
        let (split, tree, _) = ready(Mode::Local).await;
        std::fs::write(split.repo.join(".git/info/exclude"), ".env\ntarget/\n").unwrap();
        std::fs::create_dir_all(tree.join("target")).unwrap();
        std::fs::write(tree.join("target/out"), "built\n").unwrap();
        if keep {
            std::fs::write(tree.join(".env"), "SECRET=owner\n").unwrap();
        }
        let host = Arc::new(PassingReviewer::default());

        drive(&split, &mut driver(&split, &host), Utc::now()).await;

        let stored = row(&split, &split.parent).await;
        assert_eq!(stored.state, State::Delivered);
        assert_eq!(tree.exists(), keep);
        if keep {
            assert!(stored.reason.unwrap().contains(".env"));
        }
    }
}

#[tokio::test]
async fn a_tree_another_goal_works_inside_is_not_removed() {
    let (split, tree, head) = ready(Mode::Local).await;
    set_row(&split, "landing", &head).await;
    receipt(&split, &head).await;
    let other = split.admit("other", &check("base.txt")).await;
    std::fs::create_dir_all(tree.join("sub")).unwrap();
    sqlx::query(
        "UPDATE lanes SET cwd = ?
          WHERE key = (SELECT lane_key FROM supervisor_goals WHERE goal_id = ?)",
    )
    .bind(tree.join("sub").to_string_lossy().into_owned())
    .bind(&other)
    .execute(&split.pool)
    .await
    .unwrap();

    Driver::new(split.pool.clone(), Arc::clone(&split.rt), None)
        .pass(Utc::now())
        .await
        .unwrap();

    assert_eq!(row(&split, &split.parent).await.state, State::Delivered);
    assert!(tree.join("sub").exists());
}

#[tokio::test]
async fn local_push_while_offline_retries_and_then_needs_the_owner() {
    let (split, _, _) = ready(Mode::LocalPush).await;
    add_origin(&split);
    let gone = split.repo.parent().unwrap().join("gone.git");
    git(
        &split.repo,
        &["remote", "set-url", "origin", gone.to_str().unwrap()],
    );
    let base = main_of(&split.repo);
    let host = Arc::new(PassingReviewer::default());
    let mut driver = driver(&split, &host);
    let start = Utc::now();
    for attempt in 0..5 {
        drive(&split, &mut driver, start + Duration::seconds(61 * attempt)).await;
    }

    let stored = row(&split, &split.parent).await;
    assert_eq!(stored.state, State::NeedsOwner);
    assert_eq!(stored.reason_code.as_deref(), Some("offline"));
    assert_eq!(main_of(&split.repo), base);
}

#[tokio::test]
async fn ci_waiting_over_a_day_needs_the_owner() {
    let (split, _, head) = ready(Mode::Pr).await;
    set_row(&split, "waiting_ci", &head).await;
    sqlx::query(
        "UPDATE supervisor_deliveries
            SET pr_url = 'https://example.test/pr/1', ci_wait_started_at = ?",
    )
    .bind((Utc::now() - Duration::hours(25)).to_rfc3339())
    .execute(&split.pool)
    .await
    .unwrap();

    Driver::new(split.pool.clone(), Arc::clone(&split.rt), None)
        .with_gh("false")
        .pass(Utc::now())
        .await
        .unwrap();

    let stored = row(&split, &split.parent).await;
    assert_eq!(stored.state, State::NeedsOwner);
    assert_eq!(stored.reason_code.as_deref(), Some("ci_timeout"));
}

/// The transcript lines whose request id starts with `kind`.
async fn told(split: &Split, kind: &str) -> Vec<String> {
    sqlx::query_scalar(
        "SELECT text FROM supervisor_app_transcript
          WHERE instr(request_id, ?) = 1 ORDER BY rowid",
    )
    .bind(kind)
    .fetch_all(&split.pool)
    .await
    .unwrap()
}

async fn change(split: &Split, value: serde_json::Value) -> ferryx_hub::error::Result<()> {
    let change: OwnerChange = serde_json::from_value(value).unwrap();
    apply(&split.pool, &split.rt, change, &[]).await
}

/// A goal waiting for the owner's yes to merge.
async fn asking() -> (Split, String) {
    let split = Split::new("a.txt").await;
    commit(&split.parent_tree().await, "a.txt", "goal\n");
    let head = queue(&split, &split.parent, Mode::Local).await;
    let host = Arc::new(PassingReviewer::default());
    drive(&split, &mut driver(&split, &host), Utc::now()).await;
    assert_eq!(row(&split, &split.parent).await.state, State::Asking);
    (split, head)
}

#[tokio::test]
async fn the_owner_answers_by_command_and_each_end_is_told_once() {
    let (split, head) = asking().await;
    let id = split.parent.clone();
    let unknown = "0f8fad5b-d9cb-469f-a165-70867728950e";
    let refused = owner_commands::handle(&split.pool, &format!("전달 승인 {unknown}"))
        .await
        .unwrap();
    assert!(refused.contains(unknown), "{refused}");
    assert_eq!(row(&split, &id).await.state, State::Asking);
    assert!(told(&split, "delivery-end:").await.is_empty());

    assert!(
        owner_commands::handle(&split.pool, &format!("전달 승인 {id}"))
            .await
            .is_some()
    );
    assert_eq!(row(&split, &id).await.state, State::Pending);
    let host = Arc::new(PassingReviewer::default());
    drive(&split, &mut driver(&split, &host), Utc::now()).await;
    drive(&split, &mut driver(&split, &host), Utc::now()).await;

    let ends = told(&split, "delivery-end:").await;
    assert_eq!(ends.len(), 1, "once across a restart: {ends:?}");
    assert!(
        ends[0].contains("합쳤습니다") && ends[0].contains(&head[..12]),
        "{}",
        ends[0]
    );
    let late = owner_commands::handle(&split.pool, &format!("deliver no {id}"))
        .await
        .unwrap();
    assert!(late.contains("이미"), "{late}");
    assert_eq!(row(&split, &id).await.state, State::Delivered);
}

#[tokio::test]
async fn a_delivery_that_needs_the_owner_says_how_to_retry_without_codes() {
    let (split, tree, head) = ready(Mode::Local).await;
    set_row(&split, "landing", &head).await;
    receipt(&split, &head).await;
    commit(&tree, "late.txt", "late\n");
    let mut driver = Driver::new(split.pool.clone(), Arc::clone(&split.rt), None);
    driver.pass(Utc::now()).await.unwrap();
    driver.pass(Utc::now()).await.unwrap();
    let id = split.parent.clone();

    let ends = told(&split, "delivery-end:").await;
    assert_eq!(ends.len(), 1, "{ends:?}");
    assert!(
        ends[0].contains(&format!("전달 재시도 {id}")),
        "{}",
        ends[0]
    );
    assert!(!ends[0].contains("review_unavailable"), "{}", ends[0]);

    let shown = view(&split.pool, Ok(Vec::new())).await.unwrap();
    assert_eq!(shown["deliveries"][0]["canRetry"], true);
    assert_eq!(shown["deliveries"][0]["canAnswer"], false);
    let refused = change(
        &split,
        serde_json::json!({"op": "answerDelivery", "goalId": id, "approve": true}),
    )
    .await;
    assert!(refused.is_err());
    assert_eq!(row(&split, &id).await.state, State::NeedsOwner);
    change(
        &split,
        serde_json::json!({"op": "retryDelivery", "goalId": id}),
    )
    .await
    .unwrap();
    assert_eq!(row(&split, &id).await.state, State::Pending);
}

#[tokio::test]
async fn the_panel_sets_the_mode_for_later_deliveries_and_answers_this_one() {
    let (split, _) = asking().await;
    let id = split.parent.clone();
    change(
        &split,
        serde_json::json!({"op": "setDelivery", "projectId": "", "mode": "pr"}),
    )
    .await
    .unwrap();
    for refused in [
        serde_json::json!({"op": "setDelivery", "projectId": "nowhere", "mode": "local"}),
        serde_json::json!({"op": "setDelivery", "projectId": "", "mode": "squash"}),
    ] {
        assert!(change(&split, refused).await.is_err());
    }

    let shown = view(&split.pool, Ok(Vec::new())).await.unwrap();
    assert_eq!(
        shown["deliveryModes"],
        serde_json::json!([{"projectId": "", "mode": "pr"}])
    );
    assert_eq!(shown["projects"][0]["deliveryMode"], "pr");
    assert_eq!(
        shown["projects"][0]["deliveryModeSet"],
        serde_json::Value::Null
    );
    let delivery = &shown["deliveries"][0];
    assert_eq!(delivery["goalId"], id.as_str());
    assert_eq!(
        delivery["mode"], "local",
        "a change affects later deliveries"
    );
    assert_eq!(delivery["state"], "asking");
    assert_eq!(delivery["canAnswer"], true);
    assert_eq!(delivery["mergedCommit"], serde_json::Value::Null);

    change(
        &split,
        serde_json::json!({"op": "answerDelivery", "goalId": id, "approve": false}),
    )
    .await
    .unwrap();
    assert_eq!(row(&split, &id).await.state, State::Declined);
}

#[tokio::test]
async fn the_final_report_says_merged_only_for_a_recorded_delivery() {
    for delivered in [false, true] {
        let (split, _, _) = ready(Mode::Local).await;
        if delivered {
            let host = Arc::new(PassingReviewer::default());
            drive(&split, &mut driver(&split, &host), Utc::now()).await;
        }
        assert!(report_settled(&split.pool, &split.rt, &split.parent)
            .await
            .unwrap());
        let reports = told(&split, "goal-report:").await;
        assert!(reports[0].contains("전달: "), "{}", reports[0]);
        assert_eq!(
            reports[0].contains("합쳤습니다"),
            delivered,
            "{}",
            reports[0]
        );
    }
}

#[cfg(unix)]
mod unix {
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    const GH: &str = r#"#!/bin/sh
d='@DIR@'
head=$(git rev-parse HEAD)
pr() {
  printf '{"number":1,"url":"https://example.test/pr/1","state":"%s","isDraft":false,' "$1"
  printf '"headRefOid":"%s","mergeStateStatus":"CLEAN","reviewDecision":"",' "$head"
  printf '"mergeCommit":%s}' "$2"
}
case "$1 $2" in
  "pr list") echo '[]' ;;
  "pr create") echo created ;;
  "pr view")
    if [ -e "$d/merged" ]; then pr MERGED "{\"oid\":\"$head\"}"; else pr OPEN null; fi ;;
  "pr checks") printf '[{"name":"ci","bucket":"%s"}]' "$(cat "$d/bucket")" ;;
  "repo view") echo '{"mergeCommitAllowed":true}' ;;
  "pr merge")
    echo "$*" >> "$d/merges"
    [ -e "$d/queue" ] || : > "$d/merged" ;;
esac
"#;

    fn executable(path: &Path, script: &str) {
        // Copied by another process: a test forking while this one held the file open for
        // writing would make running it fail with "text file busy".
        let source = path.with_extension("source");
        std::fs::write(&source, script).unwrap();
        let copied = std::process::Command::new("cp")
            .arg(&source)
            .arg(path)
            .status()
            .unwrap();
        assert!(copied.success());
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    /// A stub `gh` whose checks answer `bucket`; returns its folder and program.
    fn stub(split: &Split, bucket: &str) -> (PathBuf, String) {
        let dir = split.repo.parent().unwrap().join("gh-stub");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("bucket"), bucket).unwrap();
        let program = dir.join("gh");
        executable(&program, &GH.replace("@DIR@", dir.to_str().unwrap()));
        (dir, program.to_string_lossy().into_owned())
    }

    fn merges(dir: &Path) -> usize {
        std::fs::read_to_string(dir.join("merges"))
            .map(|log| log.lines().count())
            .unwrap_or(0)
    }

    async fn allow_opening(split: &Split) {
        rule(split, Action::PushBranch, Decision::Allow).await;
        rule(split, Action::OpenPr, Decision::Allow).await;
    }

    #[tokio::test]
    async fn a_ready_pull_request_is_merged_at_the_reviewed_head_across_a_restart() {
        let (split, _, head) = ready(Mode::Pr).await;
        add_origin(&split);
        allow_opening(&split).await;
        let (dir, gh) = stub(&split, "pass");
        let host = Arc::new(PassingReviewer::default());
        let start = Utc::now();
        drive(&split, &mut driver(&split, &host).with_gh(&gh), start).await;
        assert_eq!(row(&split, &split.parent).await.state, State::WaitingCi);

        let mut restarted = driver(&split, &host).with_gh(&gh);
        drive(&split, &mut restarted, start + Duration::seconds(61)).await;
        drive(&split, &mut restarted, start + Duration::seconds(122)).await;

        let stored = row(&split, &split.parent).await;
        assert_eq!(stored.state, State::Delivered);
        assert_eq!(stored.merged_commit, Some(head.clone()));
        let log = std::fs::read_to_string(dir.join("merges")).unwrap();
        assert!(
            log.contains("--match-head-commit") && log.contains(&head),
            "{log}"
        );
        assert_eq!(merges(&dir), 1);
    }

    #[tokio::test]
    async fn a_queued_merge_is_waited_for_and_not_requested_twice() {
        let (split, _, _) = ready(Mode::Pr).await;
        add_origin(&split);
        allow_opening(&split).await;
        let (dir, gh) = stub(&split, "pass");
        std::fs::write(dir.join("queue"), "").unwrap();
        let host = Arc::new(PassingReviewer::default());
        let mut driver = driver(&split, &host).with_gh(&gh);
        let start = Utc::now();
        for step in 0..4 {
            drive(&split, &mut driver, start + Duration::seconds(61 * step)).await;
        }
        let stored = row(&split, &split.parent).await;
        assert_eq!(stored.state, State::WaitingCi);
        assert_eq!(stored.reason_code.as_deref(), Some("merge_queued"));
        assert_eq!(merges(&dir), 1);

        std::fs::write(dir.join("merged"), "").unwrap();
        drive(&split, &mut driver, start + Duration::seconds(300)).await;
        assert_eq!(row(&split, &split.parent).await.state, State::Delivered);
    }

    #[tokio::test]
    async fn failed_pull_request_checks_start_a_repair() {
        let (split, _, _) = ready(Mode::Pr).await;
        add_origin(&split);
        allow_opening(&split).await;
        let (dir, gh) = stub(&split, "fail");
        let host = Arc::new(PassingReviewer::default());
        drive(&split, &mut driver(&split, &host).with_gh(&gh), Utc::now()).await;

        let stored = row(&split, &split.parent).await;
        assert_eq!(stored.state, State::Repairing);
        assert_eq!(stored.reason_code.as_deref(), Some("ci_failed"));
        assert!(stored.repair_goal_id.is_some());
        assert_eq!(merges(&dir), 0);
    }

    /// Ends the repair goal the row waits for, as a worker that committed nothing does.
    async fn complete_repair(split: &Split) {
        let repair = row(split, &split.parent).await.repair_goal_id.unwrap();
        // A goal is completed only on a verified lane.
        for sql in [
            "UPDATE lanes SET status = 'verified_done'
              WHERE key = (SELECT lane_key FROM supervisor_goals WHERE goal_id = ?)",
            "UPDATE supervisor_goals SET run_state = 'completed' WHERE goal_id = ?",
        ] {
            sqlx::query(sql)
                .bind(&repair)
                .execute(&split.pool)
                .await
                .unwrap();
        }
    }

    #[tokio::test]
    async fn a_red_pipeline_reviews_an_unchanged_head_once_and_a_new_head_again() {
        for commits in [false, true] {
            let (split, tree, _) = ready(Mode::Pr).await;
            add_origin(&split);
            allow_opening(&split).await;
            let (_, gh) = stub(&split, "fail");
            let host = Arc::new(PassingReviewer::default());
            let mut driver = driver(&split, &host).with_gh(&gh);
            let start = Utc::now();
            drive(&split, &mut driver, start).await;
            {
                let requests = host.requests.lock().unwrap();
                let prompt = &requests[0].prompt;
                assert!(
                    prompt.contains("Ferryx pushes this branch to origin"),
                    "{prompt}"
                );
            }
            if commits {
                commit(&tree, "fix.txt", "fix\n");
            }
            for minutes in 1..=5 {
                if row(&split, &split.parent).await.state != State::Repairing {
                    break;
                }
                complete_repair(&split).await;
                drive(&split, &mut driver, start + Duration::minutes(minutes * 5)).await;
            }

            let stored = row(&split, &split.parent).await;
            assert_eq!(stored.state, State::NeedsOwner);
            assert_eq!(stored.reason_code.as_deref(), Some("ci_failed"));
            let reviews = if commits { 2 } else { 1 };
            assert_eq!(host.requests.lock().unwrap().len(), reviews);
        }
    }

    #[tokio::test]
    async fn approving_the_pull_request_does_not_approve_its_merge() {
        let split = Split::new("a.txt").await;
        commit(&split.parent_tree().await, "a.txt", "goal\n");
        queue(&split, &split.parent, Mode::Pr).await;
        add_origin(&split);
        let (dir, gh) = stub(&split, "pass");
        let host = Arc::new(PassingReviewer::default());
        let mut driver = driver(&split, &host).with_gh(&gh);
        let start = Utc::now();
        drive(&split, &mut driver, start).await;
        assert_eq!(
            row(&split, &split.parent).await.reason_code.as_deref(),
            Some("awaiting_open_approval")
        );
        assert!(approve(&split.pool, &split.rt, &split.parent)
            .await
            .unwrap());
        drive(&split, &mut driver, start).await;
        drive(&split, &mut driver, start + Duration::seconds(61)).await;
        assert_eq!(
            row(&split, &split.parent).await.reason_code.as_deref(),
            Some("awaiting_merge_approval")
        );
        assert_eq!(merges(&dir), 0);

        let reviews = host.requests.lock().unwrap().len();
        assert!(approve(&split.pool, &split.rt, &split.parent)
            .await
            .unwrap());
        drive(&split, &mut driver, start + Duration::seconds(122)).await;
        assert_eq!(row(&split, &split.parent).await.state, State::Delivered);
        assert_eq!(host.requests.lock().unwrap().len(), reviews);
    }

    #[tokio::test]
    async fn a_refused_push_after_landing_says_main_moved_and_retry_pushes_it() {
        let (split, _, head) = ready(Mode::LocalPush).await;
        let origin = add_origin(&split);
        let base = main_of(&origin);
        let hook = origin.join("hooks").join("pre-receive");
        std::fs::create_dir_all(origin.join("hooks")).unwrap();
        executable(&hook, "#!/bin/sh\nexit 1\n");
        let host = Arc::new(PassingReviewer::default());
        drive(&split, &mut driver(&split, &host), Utc::now()).await;

        let stored = row(&split, &split.parent).await;
        assert_eq!(stored.state, State::NeedsOwner);
        assert_eq!(stored.reason_code.as_deref(), Some("push_rejected"));
        assert_eq!(main_of(&split.repo), head);
        assert_eq!(main_of(&origin), base);

        std::fs::remove_file(&hook).unwrap();
        assert!(retry(&split.pool, &split.rt, &split.parent).await.unwrap());
        drive(&split, &mut driver(&split, &host), Utc::now()).await;
        assert_eq!(row(&split, &split.parent).await.state, State::Delivered);
        assert_eq!(main_of(&origin), head);
    }
}
