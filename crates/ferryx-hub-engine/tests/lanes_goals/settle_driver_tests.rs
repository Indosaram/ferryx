//! Settling due claims and the startup resume. Time is passed in: nothing sleeps.
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use chrono::Utc;
use ferryx_hub_core::error::Result;
use ferryx_hub_engine::lanes::settle::{
    claim_done, resume_recorded_close_intents, settle_due, ClaimRequest, Settler,
};
use ferryx_hub_engine::lanes::settle_close::close_intent;
use ferryx_hub_engine::lanes::settle_close::record_close_intent;
use ferryx_hub_engine::lanes::settle_close::CLAIM_EVENT;
use ferryx_hub_engine::lanes::settle_stop::SessionStopper;
use ferryx_hub_engine::lanes::state::{insert_lane, status_of, transition, LaneStatus};
use sqlx::SqlitePool;

fn git(root: &Path, args: &[&str]) {
    let output = ferryx_hub_core::child_env::std_command("git")
        .args([
            "-c",
            "user.name=qa",
            "-c",
            "user.email=qa@example.invalid",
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
}

/// A clean repository whose HEAD is also `refs/remotes/origin/main`.
fn repo() -> PathBuf {
    let root = std::env::temp_dir().join(format!("ferryx-due6-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&root).unwrap();
    git(&root, &["init", "-q"]);
    std::fs::write(root.join("marker"), "ok").unwrap();
    git(&root, &["add", "marker"]);
    git(&root, &["commit", "-q", "-m", "marker"]);
    git(&root, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
    root
}

async fn working_lane(pool: &SqlitePool, key: &str, cwd: &Path) {
    insert_lane(
        pool,
        key,
        "due",
        "lead",
        &cwd.to_string_lossy(),
        "file marker",
    )
    .await
    .unwrap();
    transition(pool, key, LaneStatus::Working, None)
        .await
        .unwrap();
}

#[tokio::test]
async fn a_claim_without_a_supervisor_goal_settles_when_its_window_elapses() {
    // Given a claimed lane that has no supervisor_goals row
    ferryx_hub_engine::install();
    let pool = ferryx_hub_core::storage::memory().await.unwrap();
    let rt = ferryx_hub_engine::supervisor::SupervisorRuntime::of_test_thread();
    let root = repo();
    working_lane(&pool, "lane-a", &root).await;
    let cwd = root.to_string_lossy().into_owned();
    let claim = claim_done(
        &pool,
        ClaimRequest {
            target: ferryx_hub_engine::lanes::settle::SettleTarget {
                key: "lane-a",
                cwd: &cwd,
            },
            evidence: "marker exists",
            advisory: None,
        },
        Utc::now(),
    )
    .await
    .unwrap();
    let settler = Settler {
        pool: &pool,
        runtime: &rt,
        stopper: None,
    };

    // While the objection window is open nothing settles
    let early = claim.close_at - chrono::Duration::seconds(1);
    assert!(settle_due(settler, early).await.unwrap());
    assert_eq!(
        status_of(&pool, "lane-a").await.unwrap(),
        Some(LaneStatus::DoneClaimed)
    );

    // Then the elapsed window settles it without anyone calling settle_claim
    assert!(settle_due(settler, claim.close_at).await.unwrap());
    assert_eq!(
        status_of(&pool, "lane-a").await.unwrap(),
        Some(LaneStatus::VerifiedDone)
    );
    std::fs::remove_dir_all(&root).unwrap();
}

#[tokio::test]
async fn an_open_window_whose_notice_was_lost_is_announced_once() {
    ferryx_hub_engine::install();
    let pool = ferryx_hub_core::storage::memory().await.unwrap();
    let rt = ferryx_hub_engine::supervisor::SupervisorRuntime::of_test_thread();
    let root = repo();
    working_lane(&pool, "lane-a", &root).await;
    let cwd = root.to_string_lossy().into_owned();
    let claim = claim_done(
        &pool,
        ClaimRequest {
            target: ferryx_hub_engine::lanes::settle::SettleTarget {
                key: "lane-a",
                cwd: &cwd,
            },
            evidence: "marker exists",
            advisory: None,
        },
        Utc::now(),
    )
    .await
    .unwrap();
    // As a hub that died between opening the window and telling the lead left it.
    sqlx::query("DELETE FROM lane_events WHERE kind = ?")
        .bind(CLAIM_EVENT)
        .execute(&pool)
        .await
        .unwrap();
    let settler = Settler {
        pool: &pool,
        runtime: &rt,
        stopper: None,
    };
    let early = claim.close_at - chrono::Duration::seconds(1);

    assert!(settle_due(settler, early).await.unwrap());
    assert!(settle_due(settler, early).await.unwrap());

    let told: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM lane_events WHERE kind = ?")
        .bind(CLAIM_EVENT)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(told, 1);
    std::fs::remove_dir_all(&root).unwrap();
}

#[tokio::test]
async fn a_crash_after_a_goal_commit_resumes_a_working_lane_to_verified_done() {
    // Given a lane still Working whose close intent was committed (completion.rs crashed)
    let pool = ferryx_hub_core::storage::memory().await.unwrap();
    let root = repo();
    working_lane(&pool, "lane-a", &root).await;
    record_close_intent(&pool, "lane-a", "goal converged", Utc::now())
        .await
        .unwrap();
    // and a check that would fail now: resume must not re-run it
    std::fs::remove_file(root.join("marker")).unwrap();

    // When the hub starts
    let resumed = resume_recorded_close_intents(&pool, None).await.unwrap();

    // Then the lane is finished from the intent
    assert_eq!(resumed, 1);
    assert_eq!(
        status_of(&pool, "lane-a").await.unwrap(),
        Some(LaneStatus::VerifiedDone)
    );
    std::fs::remove_dir_all(&root).unwrap();
}

/// Records, at the moment of the stop, whether the intent was persisted and the tree existed.
struct Recorder {
    pool: SqlitePool,
    tree: PathBuf,
    seen: Mutex<Vec<(String, bool, bool)>>,
}

#[async_trait::async_trait]
impl SessionStopper for Recorder {
    async fn stop(&self, _host: Option<&str>, session_id: &str, lane_key: &str) -> Result<()> {
        let intent = close_intent(&self.pool, lane_key).await?.is_some();
        self.seen
            .lock()
            .unwrap()
            .push((session_id.to_owned(), intent, self.tree.exists()));
        Ok(())
    }
}

#[tokio::test]
async fn closing_stops_the_session_after_the_intent_and_before_the_worktree_goes() {
    // Given a Working lane with a session and a registered, clean worktree
    let pool = ferryx_hub_core::storage::memory().await.unwrap();
    let root = repo();
    working_lane(&pool, "lane-a", &root).await;
    ferryx_hub_engine::lanes::state::set_pane(&pool, "lane-a", "pane-9")
        .await
        .unwrap();
    let tree = std::env::temp_dir().join(format!("ferryx-due6-wt-{}", uuid::Uuid::new_v4()));
    git(
        &root,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "lane/lane-a",
            &tree.to_string_lossy(),
        ],
    );
    let tree = std::fs::canonicalize(&tree).unwrap();
    sqlx::query(
        "INSERT INTO lane_owned_worktrees(lane_key, path, state, repo, branch, start_commit)
         VALUES('lane-a', ?, 'registered', ?, 'lane/lane-a', NULL)",
    )
    .bind(tree.to_string_lossy().as_ref())
    .bind(root.to_string_lossy().as_ref())
    .execute(&pool)
    .await
    .unwrap();
    record_close_intent(&pool, "lane-a", "goal converged", Utc::now())
        .await
        .unwrap();
    let recorder = Recorder {
        pool: pool.clone(),
        tree: tree.clone(),
        seen: Mutex::new(Vec::new()),
    };

    // When the close is finished
    resume_recorded_close_intents(&pool, Some(&recorder))
        .await
        .unwrap();

    // Then stop ran once, with the intent persisted and the tree still present, and the tree is gone after
    assert_eq!(
        *recorder.seen.lock().unwrap(),
        vec![("pane-9".to_owned(), true, true)]
    );
    assert!(!tree.exists());
    std::fs::remove_dir_all(&root).unwrap();
}
