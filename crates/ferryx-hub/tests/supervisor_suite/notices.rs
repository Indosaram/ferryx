//! The notice relay: every stored owner notice becomes exactly one message, or is accepted with
//! the reason nothing is said.

use std::sync::Arc;

use ferryx_hub::goals::contract::RequirementSpec;
use ferryx_hub::goals::types::GoalMode;
use ferryx_hub::supervisor::admission::OperationClass;
use ferryx_hub::supervisor::goal_report::session_of;
use ferryx_hub::supervisor::notice_relay::deliver_due;
use ferryx_hub::supervisor::*;
use ferryx_hub_work::{limits, BlockKind, BlockRef, Command};
use sqlx::SqlitePool;

use crate::work;

const OWNER: &str = "slack:T1:U-owner";
const HOST: &str = "host-a";
const REPO: &str = "/home/owner/code/ferryx";

struct Fixture {
    pool: SqlitePool,
    rt: Arc<SupervisorRuntime>,
    supervisor_id: String,
    project_id: String,
}

async fn fixture() -> Fixture {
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
    Fixture {
        pool,
        rt: SupervisorRuntime::of_test_thread(),
        supervisor_id: identity.supervisor_id,
        project_id: project.project_id,
    }
}

impl Fixture {
    async fn goal(&self, adapter: ChannelProvider, binding: Option<String>, n: u32) -> String {
        let request = AdmitRequest {
            supervisor_id: self.supervisor_id.clone(),
            owner_principal: OWNER.into(),
            source_adapter: adapter,
            source_message_id: format!("{}:notice-{n}", adapter.as_str()),
            body: "Finish the fetch cache".into(),
            project_id: self.project_id.clone(),
            channel_binding_id: binding,
            target: ExecutionTarget {
                kind: ExecutionKind::Pty,
                host_id: HOST.into(),
            },
            title: format!("Finish the fetch cache {n}"),
            cwd: REPO.into(),
            instruction: "Finish the fetch cache and run the verifier.".into(),
            requirements: vec![RequirementSpec {
                id: "r1".into(),
                text: "the fetch cache is wired".into(),
                verifier: "cargo test passes".into(),
            }],
            mode: GoalMode::Supervised,
            turn_limit: 5,
            operation_grant: vec![OperationClass::Edit],
        };
        admit_request_bound(&self.pool, &self.rt, &request, &AdmitTerms::default(), None)
            .await
            .unwrap()
            .receipt
            .goal_id
    }

    /// A Slack thread bound to the supervisor, and the session its replies are queued under.
    async fn slack(&self) -> (String, String) {
        let provider = ferryx_hub::chat::slack::PROVIDER;
        let address = ChannelAddress {
            provider,
            workspace_id: "T1".into(),
            account_id: "B1".into(),
            channel_id: "C1".into(),
            thread_id: "111.222".into(),
            owner_principal: OWNER.into(),
        };
        let binding = bind_channel(&self.pool, &self.supervisor_id, &address, None, None)
            .await
            .unwrap();
        let session = session_of(provider, "C1", "111.222", OWNER).storage_key();
        (binding.binding_id, session)
    }

    /// A goal from that thread which now needs the owner's answer.
    async fn asking_goal(&self) -> (String, String) {
        let (binding, session) = self.slack().await;
        let goal = self
            .goal(ferryx_hub::chat::slack::PROVIDER, Some(binding), 1)
            .await;
        ask(&self.pool, &goal).await;
        (goal, session)
    }

    async fn deliver(&self, now_ms: i64) -> usize {
        deliver_due(&self.pool, &self.rt, now_ms).await.unwrap()
    }
}

async fn ask(pool: &SqlitePool, goal_id: &str) {
    let hold = Command::OpenBlock {
        kind: BlockKind::OwnerDecision,
        reference: None,
        detail: Some("which project should this run in?".to_owned()),
    };
    work::command(pool, goal_id, hold).await;
}

/// A time at which every notice written so far is due.
fn soon() -> i64 {
    chrono::Utc::now().timestamp_millis() + 1_000
}

async fn count(pool: &SqlitePool, sql: &str) -> i64 {
    sqlx::query_scalar(sql).fetch_one(pool).await.unwrap()
}

async fn messages(pool: &SqlitePool) -> [i64; 2] {
    [
        count(pool, "SELECT COUNT(*) FROM chat_outbox").await,
        count(pool, "SELECT COUNT(*) FROM supervisor_app_transcript").await,
    ]
}

/// Why each notice of `goal_id` was accepted; `None` while it still waits.
async fn accepted(pool: &SqlitePool, goal_id: &str) -> Vec<Option<String>> {
    sqlx::query_scalar(
        "SELECT json_extract(payload, '$.accepted') FROM work_outbox WHERE goal_id = ?",
    )
    .bind(goal_id)
    .fetch_all(pool)
    .await
    .unwrap()
}

#[tokio::test]
async fn a_slack_goal_that_needs_an_answer_is_told_once_in_its_thread() {
    let fx = fixture().await;
    let (goal, session) = fx.asking_goal().await;

    assert_eq!(fx.deliver(soon()).await, 1);
    let sessions: Vec<String> = sqlx::query_scalar("SELECT session_key FROM chat_outbox")
        .fetch_all(&fx.pool)
        .await
        .unwrap();
    assert_eq!(sessions, [session]);
    assert_eq!(accepted(&fx.pool, &goal).await, [Some("told".to_owned())]);

    assert_eq!(fx.deliver(soon()).await, 0);
    assert_eq!(messages(&fx.pool).await, [1, 0]);
}

#[tokio::test]
async fn an_app_goal_is_told_in_the_transcript_under_the_notice_key() {
    let fx = fixture().await;
    let goal = fx.goal(ChannelProvider::DESKTOP, None, 1).await;
    ask(&fx.pool, &goal).await;
    let key: String = sqlx::query_scalar("SELECT notice_key FROM work_outbox WHERE goal_id = ?")
        .bind(&goal)
        .fetch_one(&fx.pool)
        .await
        .unwrap();

    assert_eq!(fx.deliver(soon()).await, 1);
    let ids: Vec<String> = sqlx::query_scalar("SELECT request_id FROM supervisor_app_transcript")
        .fetch_all(&fx.pool)
        .await
        .unwrap();
    assert_eq!(ids, [key]);
    assert_eq!(messages(&fx.pool).await, [0, 1]);
}

/// Makes every write count down, aborting the one that reaches zero.
async fn arm_faults(pool: &SqlitePool) {
    let tables: Vec<String> = sqlx::query_scalar(
        "SELECT name FROM pragma_table_list
          WHERE schema = 'main' AND type = 'table'
            AND name NOT LIKE 'sqlite_%' AND name <> '_sqlx_migrations'",
    )
    .fetch_all(pool)
    .await
    .unwrap();
    let mut script = String::from(
        "CREATE TABLE test_fault(left_writes INTEGER NOT NULL);
         INSERT INTO test_fault VALUES(0);",
    );
    for table in tables {
        for operation in ["INSERT", "UPDATE", "DELETE"] {
            script.push_str(&format!(
                "CREATE TRIGGER \"fault_{table}_{operation}\" BEFORE {operation} ON \"{table}\"
                 BEGIN
                   UPDATE test_fault SET left_writes = left_writes - 1;
                   SELECT RAISE(ABORT, 'INJECTED') FROM test_fault WHERE left_writes = 0;
                 END;"
            ));
        }
    }
    sqlx::raw_sql(&script).execute(pool).await.unwrap();
}

/// Aborts the `n`-th write from now; zero aborts none.
async fn fail_at(pool: &SqlitePool, n: i64) {
    sqlx::query("UPDATE test_fault SET left_writes = ?")
        .bind(n)
        .execute(pool)
        .await
        .unwrap();
}

#[tokio::test]
async fn an_abort_at_any_write_still_ends_in_exactly_one_message() {
    for n in 1..64 {
        let fx = fixture().await;
        let (goal, _) = fx.asking_goal().await;
        arm_faults(&fx.pool).await;
        fail_at(&fx.pool, n).await;
        let now = soon();
        // The aborted pass may report the error or keep the notice for later.
        let first = deliver_due(&fx.pool, &fx.rt, now).await;
        let untouched = matches!(first, Ok(1));
        fail_at(&fx.pool, 0).await;
        fx.deliver(now + limits::NOTICE_RETRY_LAST_MS).await;

        assert_eq!(messages(&fx.pool).await, [1, 0], "abort at write {n}");
        assert_eq!(
            accepted(&fx.pool, &goal).await,
            [Some("told".to_owned())],
            "abort at write {n}"
        );
        if untouched {
            assert!(n > 1, "no write was ever aborted");
            return;
        }
    }
    panic!("the relay never got through without an abort");
}

#[tokio::test]
async fn a_failing_gate_is_retried_later_and_later_and_then_tells_once() {
    let fx = fixture().await;
    let (goal, _) = fx.asking_goal().await;
    sqlx::raw_sql(
        "CREATE TRIGGER gate_down BEFORE INSERT ON chat_outbox
         BEGIN SELECT RAISE(ABORT, 'INJECTED'); END;",
    )
    .execute(&fx.pool)
    .await
    .unwrap();

    let mut now = soon();
    for (attempt, delay) in (1_i64..).zip(limits::NOTICE_RETRY_MS) {
        assert_eq!(fx.deliver(now).await, 0);
        let (attempts, next): (i64, i64) =
            sqlx::query_as("SELECT attempts, next_attempt_at_ms FROM work_outbox")
                .fetch_one(&fx.pool)
                .await
                .unwrap();
        assert_eq!((attempts, next), (attempt, now + delay));
        now = next;
    }

    sqlx::query("DROP TRIGGER gate_down")
        .execute(&fx.pool)
        .await
        .unwrap();
    assert_eq!(fx.deliver(now).await, 1);
    assert_eq!(messages(&fx.pool).await, [1, 0]);
    assert_eq!(accepted(&fx.pool, &goal).await, [Some("told".to_owned())]);
    assert_eq!(count(&fx.pool, "SELECT attempts FROM work_outbox").await, 3);
}

#[tokio::test]
async fn a_finished_plan_part_is_left_to_its_parent() {
    let fx = fixture().await;
    let parent = fx.goal(ChannelProvider::DESKTOP, None, 1).await;
    let part = fx.goal(ChannelProvider::DESKTOP, None, 2).await;
    sqlx::query(
        "INSERT INTO supervisor_goal_parts(child_goal_id, parent_goal_id, part_key, position)
         VALUES(?, ?, 'part', 1)",
    )
    .bind(&part)
    .bind(&parent)
    .execute(&fx.pool)
    .await
    .unwrap();
    work::start(&fx.pool, &part, "run-part", "pane-part").await;
    work::succeed(&fx.pool, &part).await;
    work::complete(&fx.pool, &part).await;

    // The helper finishes the goal a week ahead of the clock.
    fx.deliver(soon() + 8 * 24 * 60 * 60 * 1000).await;

    assert_eq!(
        accepted(&fx.pool, &part).await,
        [Some("spoken_by_parent".to_owned())]
    );
    assert_eq!(messages(&fx.pool).await, [0, 0]);
}

#[tokio::test]
async fn a_hold_a_part_shares_with_its_parent_is_asked_once() {
    let fx = fixture().await;
    let parent = fx.goal(ChannelProvider::DESKTOP, None, 1).await;
    let part = fx.goal(ChannelProvider::DESKTOP, None, 2).await;
    sqlx::query(
        "INSERT INTO supervisor_goal_parts(child_goal_id, parent_goal_id, part_key, position)
         VALUES(?, ?, 'part', 1)",
    )
    .bind(&part)
    .bind(&parent)
    .execute(&fx.pool)
    .await
    .unwrap();
    for goal in [&parent, &part] {
        let hold = Command::OpenBlock {
            kind: BlockKind::OwnerDecision,
            reference: Some(BlockRef::Code("SCOPE_NEEDS_OWNER".to_owned())),
            detail: None,
        };
        work::command(&fx.pool, goal, hold).await;
    }

    fx.deliver(soon()).await;

    assert_eq!(
        accepted(&fx.pool, &part).await,
        [Some("spoken_by_parent".to_owned())]
    );
    assert_eq!(accepted(&fx.pool, &parent).await, [Some("told".to_owned())]);
    assert_eq!(messages(&fx.pool).await, [0, 1]);
}

#[tokio::test]
async fn the_goals_stopped_at_the_upgrade_share_one_message_per_conversation() {
    let fx = fixture().await;
    let (binding, _) = fx.slack().await;
    for n in 1..=3 {
        let goal = fx
            .goal(ferryx_hub::chat::slack::PROVIDER, Some(binding.clone()), n)
            .await;
        work::pause(&fx.pool, &goal).await;
        // The row the migration to the work core writes.
        sqlx::query(
            "INSERT INTO work_outbox(notice_key, goal_id, goal_revision, kind, payload,
                    created_at_ms, next_attempt_at_ms)
             SELECT 'upgrade:' || goal_id, goal_id, revision, 'stopped_at_upgrade',
                    json_object('was', 'paused', 'detail', ''), ?1, ?1
               FROM supervisor_goals WHERE goal_id = ?2",
        )
        .bind(chrono::Utc::now().timestamp_millis())
        .bind(&goal)
        .execute(&fx.pool)
        .await
        .unwrap();
    }

    fx.deliver(soon()).await;

    assert_eq!(messages(&fx.pool).await, [1, 0]);
    let told: i64 = count(
        &fx.pool,
        "SELECT COUNT(*) FROM work_outbox WHERE accepted_at_ms IS NOT NULL",
    )
    .await;
    assert_eq!(told, 3);
}

#[tokio::test]
async fn a_notice_of_a_closed_block_is_accepted_without_a_message() {
    let fx = fixture().await;
    let (goal, _) = fx.asking_goal().await;
    let approve = Command::Approve {
        revision: work::load(&fx.pool, &goal).await.revision,
        grant_present: true,
    };
    work::command(&fx.pool, &goal, approve).await;

    fx.deliver(soon()).await;

    assert_eq!(
        accepted(&fx.pool, &goal).await,
        [Some("settled".to_owned())]
    );
    assert_eq!(messages(&fx.pool).await, [0, 0]);
}
