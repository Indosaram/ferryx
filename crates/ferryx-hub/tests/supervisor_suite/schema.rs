use crate::work;
use ferryx_hub_work::store::StoreError;
use ferryx_hub_work::testkit::ready_dispatches;
use ferryx_hub_work::{
    Attempt, Command, NotSentReason, Phase, Refusal, RunOutcome, SendResolution,
};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;

use chrono::Utc;
use sqlx::error::BoxDynError;
use sqlx::migrate::{Migration, MigrationSource, Migrator};
use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
use sqlx::SqlitePool;

use ferryx_hub::goals::contract::{contract_of, RequirementSpec};
use ferryx_hub::goals::types::GoalMode;
use ferryx_hub::supervisor::*;

/// Last migration of a hub that predates the unified supervisor.
const OLD_SCHEMA_VERSION: i64 = 21;

/// Version of the migration under test.
const SUPERVISOR_SCHEMA_VERSION: i64 = 22;

/// Last migration before Telegram and system adapters were accepted (0074).
const PRE_TELEGRAM_SCHEMA_VERSION: i64 = 73;

const SUPERVISOR_TABLES: &[&str] = &[
    "supervisor_identity",
    "supervisor_projects",
    "supervisor_project_hosts",
    "supervisor_channel_bindings",
    "supervisor_goals",
    "supervisor_requests",
    "supervisor_execution_bindings",
    "supervisor_dispatches",
    "supervisor_waits",
    "supervisor_wait_events",
    "supervisor_pending_wakes",
];

const OWNER: &str = "slack:T1:U-owner";
const STRANGER: &str = "slack:T1:U-stranger";
const HOST: &str = "host-a";
const BODY: &str = "Create result.txt containing READY. Run the verifier.";

type Resolved = Pin<Box<dyn Future<Output = Result<Vec<Migration>, BoxDynError>> + Send>>;

/// The embedded migrations up to and including a version: the schema an existing hub has.
#[derive(Debug)]
struct SchemaUpTo(i64);

impl MigrationSource<'static> for SchemaUpTo {
    fn resolve(self) -> Resolved {
        Box::pin(async move {
            Ok(ferryx_hub::storage::migrator()
                .iter()
                .filter(|migration| migration.version <= self.0)
                .cloned()
                .collect())
        })
    }
}

/// An in-memory database with no migrations applied. One connection: each connection of a
/// memory pool would be a different database.
async fn bare_memory_pool() -> SqlitePool {
    let options = "sqlite::memory:"
        .parse::<SqliteConnectOptions>()
        .unwrap()
        .foreign_keys(true);
    SqlitePoolOptions::new()
        .max_connections(1)
        .min_connections(1)
        .idle_timeout(None)
        .max_lifetime(None)
        .connect_with(options)
        .await
        .unwrap()
}

/// A WAL file database with several connections, so writers really contend.
async fn file_pool() -> (SqlitePool, PathBuf) {
    let dir = std::env::temp_dir().join(format!("ferryx-hub-supervisor-{}", uuid::Uuid::new_v4()));
    tokio::fs::create_dir_all(&dir).await.unwrap();
    let pool = ferryx_hub::storage::connect(&dir.join("hub.sqlite"))
        .await
        .unwrap();
    (pool, dir)
}

struct Fixture {
    pool: SqlitePool,
    identity: SupervisorIdentity,
    project: Project,
}

fn good_end() -> RunOutcome {
    RunOutcome::Ok {
        response: "done".to_owned(),
        waits: Vec::new(),
    }
}

fn not_sent(attempt: &Attempt) -> Command {
    Command::NotSent {
        attempt: attempt.clone(),
        reason: NotSentReason::LeaseLost,
    }
}

fn started_as(attempt: &Attempt, session: &str) -> Command {
    Command::Started {
        attempt: attempt.clone(),
        session: session.to_owned(),
    }
}

fn ended(attempt: &Attempt) -> Command {
    Command::RunEnded {
        attempt: attempt.clone(),
        outcome: good_end(),
        usage: None,
    }
}

fn unknown(attempt: &Attempt) -> Command {
    Command::SendUnknown {
        attempt: attempt.clone(),
        code: "SEND_TIMEOUT".to_owned(),
    }
}

/// The owner answers an uncertain delivery with "send it again".
async fn resend(pool: &SqlitePool, goal_id: &str) {
    let revision = work::load(pool, goal_id).await.revision;
    let resolve = Command::ResolveSend {
        revision,
        resolution: SendResolution::Resend,
    };
    work::command(pool, goal_id, resolve).await;
}

async fn state_of(pool: &SqlitePool, goal_id: &str) -> (RunState, i64) {
    let goal = goal_of(pool, goal_id).await.unwrap().unwrap();
    (goal.run_state, goal.revision)
}

/// Every row of the goal's dispatches: what a refused command must leave alone.
async fn dispatch_rows(pool: &SqlitePool, goal_id: &str) -> Vec<(String, String, Option<String>)> {
    sqlx::query_as(
        "SELECT request_id, state, run_id FROM supervisor_dispatches
         WHERE goal_id = ? ORDER BY id",
    )
    .bind(goal_id)
    .fetch_all(pool)
    .await
    .unwrap()
}

/// A command the work core refuses: nothing of the goal moves.
async fn refused(pool: &SqlitePool, goal_id: &str, command: Command) -> Refusal {
    let before = (
        state_of(pool, goal_id).await,
        dispatch_rows(pool, goal_id).await,
    );
    let outcome = work::try_command(pool, goal_id, command).await;
    let Err(StoreError::Refused(refusal)) = outcome else {
        panic!("the command must be refused");
    };
    assert_eq!(
        before,
        (
            state_of(pool, goal_id).await,
            dispatch_rows(pool, goal_id).await
        )
    );
    refusal
}

async fn fixture_on(pool: SqlitePool) -> Fixture {
    fixture_of(pool, OWNER).await
}

async fn fixture_of(pool: SqlitePool, owner: &str) -> Fixture {
    let identity = ensure_identity(&pool, owner).await.unwrap();
    let project = create_project(
        &pool,
        &identity.supervisor_id,
        "ferryx",
        "github.com/example/ferryx",
    )
    .await
    .unwrap();
    bind_project_host(
        &pool,
        &project.project_id,
        HOST,
        "/home/owner/code/ferryx/.git",
    )
    .await
    .unwrap();
    Fixture {
        pool,
        identity,
        project,
    }
}

async fn fixture() -> Fixture {
    fixture_on(ferryx_hub::storage::memory().await.unwrap()).await
}

fn request(fixture: &Fixture, message_id: &str, body: &str) -> AdmitRequest {
    AdmitRequest {
        supervisor_id: fixture.identity.supervisor_id.clone(),
        owner_principal: OWNER.into(),
        source_adapter: ferryx_hub::chat::slack::PROVIDER,
        source_message_id: message_id.into(),
        body: body.into(),
        project_id: fixture.project.project_id.clone(),
        channel_binding_id: None,
        target: ExecutionTarget {
            kind: ExecutionKind::Pty,
            host_id: HOST.into(),
        },
        title: "Write result.txt".into(),
        cwd: "/home/owner/code/ferryx".into(),
        instruction: body.into(),
        requirements: vec![RequirementSpec {
            id: "r1".into(),
            text: "result.txt contains READY".into(),
            verifier: "verify.sh exits 0".into(),
        }],
        mode: GoalMode::Full,
        turn_limit: DEFAULT_TURN_LIMIT,
        operation_grant: Vec::new(),
    }
}

async fn admit(fixture: &Fixture, message_id: &str) -> AdmissionReceipt {
    admit_across_schemas(&fixture.pool, &request(fixture, message_id, BODY)).await
}

/// Admits `request` into `pool`. A database still on an older schema cannot take today's
/// admission, so the goal is admitted on a current one holding the same rows, and the new rows are
/// copied back in the columns the old schema has.
async fn admit_across_schemas(pool: &SqlitePool, request: &AdmitRequest) -> AdmissionReceipt {
    let rt = ferryx_hub::supervisor::SupervisorRuntime::of_test_thread();
    let old: bool = sqlx::query_scalar(
        "SELECT COUNT(*) = 0 FROM pragma_table_info('supervisor_goals') WHERE name = 'phase'",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    if !old {
        return admit_request(pool, &rt, request).await.unwrap().receipt;
    }
    let current = ferryx_hub::storage::memory().await.unwrap();
    copy_rows(pool, &current).await;
    let receipt = admit_request(&current, &rt, request).await.unwrap().receipt;
    copy_rows(&current, pool).await;
    receipt
}

/// Copies every row of `from` that `to` lacks, in the columns both have.
async fn copy_rows(from: &SqlitePool, to: &SqlitePool) {
    let names = "SELECT name FROM sqlite_master WHERE type = 'table'
                  AND name NOT LIKE 'sqlite%' AND name NOT LIKE '\\_%' ESCAPE '\\'
                  AND sql NOT LIKE 'CREATE VIRTUAL%'";
    let tables: Vec<String> = sqlx::query_scalar(names).fetch_all(from).await.unwrap();
    let mut conn = to.acquire().await.unwrap();
    sqlx::query("PRAGMA foreign_keys = OFF")
        .execute(&mut *conn)
        .await
        .unwrap();
    for table in tables {
        let written: Vec<String> =
            sqlx::query_scalar("SELECT name FROM pragma_table_info(?) ORDER BY cid")
                .bind(&table)
                .fetch_all(&mut *conn)
                .await
                .unwrap();
        // `table_xinfo` also lists generated columns, such as today's `run_state`.
        let held: Vec<String> = sqlx::query_scalar("SELECT name FROM pragma_table_xinfo(?)")
            .bind(&table)
            .fetch_all(from)
            .await
            .unwrap();
        let columns: Vec<String> = written.into_iter().filter(|c| held.contains(c)).collect();
        if columns.is_empty() {
            continue;
        }
        let quoted: Vec<String> = columns.iter().map(|c| format!("quote(\"{c}\")")).collect();
        let select = format!("SELECT {} FROM \"{table}\"", quoted.join(" || ',' || "));
        let rows: Vec<String> = sqlx::query_scalar(&select).fetch_all(from).await.unwrap();
        for row in rows {
            let insert = format!(
                "INSERT OR IGNORE INTO \"{table}\"(\"{}\") VALUES({row})",
                columns.join("\",\"")
            );
            sqlx::raw_sql(&insert).execute(&mut *conn).await.unwrap();
        }
    }
    sqlx::query("PRAGMA foreign_keys = ON")
        .execute(&mut *conn)
        .await
        .unwrap();
}

async fn dispatch_state(pool: &SqlitePool, request_id: &str) -> String {
    sqlx::query_scalar("SELECT state FROM supervisor_dispatches WHERE request_id = ?")
        .bind(request_id)
        .fetch_one(pool)
        .await
        .unwrap()
}

/// A started, unsettled dispatch on the binding's current generation, run and session.
async fn live(pool: &SqlitePool, goal_id: &str) -> bool {
    sqlx::query_scalar(
        "SELECT EXISTS(
            SELECT 1 FROM supervisor_dispatches d
            JOIN supervisor_execution_bindings b ON b.goal_id = d.goal_id
            WHERE d.goal_id = ? AND d.state = 'started' AND d.generation = b.generation
              AND d.run_id = b.run_id AND d.provider_session_id = b.provider_session_id)",
    )
    .bind(goal_id)
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn count(pool: &SqlitePool, sql: &str) -> i64 {
    sqlx::query_scalar(sql).fetch_one(pool).await.unwrap()
}

async fn ready_intents(pool: &SqlitePool) -> i64 {
    count(
        pool,
        "SELECT COUNT(*) FROM supervisor_dispatches WHERE state = 'ready'",
    )
    .await
}

/// Rows of every table one admission writes: lane, contract, requirement, goal, binding,
/// request and dispatch intent.
async fn admission_rows(pool: &SqlitePool) -> [i64; 7] {
    [
        count(pool, "SELECT COUNT(*) FROM lanes WHERE key LIKE 'sv-%'").await,
        count(
            pool,
            "SELECT COUNT(*) FROM lane_goal WHERE lane_key LIKE 'sv-%'",
        )
        .await,
        count(
            pool,
            "SELECT COUNT(*) FROM lane_goal_requirements WHERE lane_key LIKE 'sv-%'",
        )
        .await,
        count(pool, "SELECT COUNT(*) FROM supervisor_goals").await,
        count(pool, "SELECT COUNT(*) FROM supervisor_execution_bindings").await,
        count(pool, "SELECT COUNT(*) FROM supervisor_requests").await,
        count(pool, "SELECT COUNT(*) FROM supervisor_dispatches").await,
    ]
}

/// Tables 0951 moved into `supervisor_memory` and `supervisor_memory_injections`; the rows are
/// followed by `one_memory_store_keeps_every_row`.
const MERGED_INTO_ONE_MEMORY: [&str; 5] = [
    "lesson_injections",
    "lesson_turn_injections",
    "memories",
    "supervisor_lessons",
    "supervisor_owner_memory",
];

/// Whether a later migration took the table away: the merged ones, and the lane pauses 0980 turned
/// into blocks and 0983 dropped.
fn is_gone(table: &str) -> bool {
    table == "lane_pauses" || MERGED_INTO_ONE_MEMORY.contains(&table)
}

/// Row count of every table except the migration ledger.
async fn row_counts(pool: &SqlitePool) -> BTreeMap<String, i64> {
    let tables: Vec<String> = sqlx::query_scalar(
        "SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT IN ('_sqlx_migrations', 'sqlite_sequence')
         ORDER BY name",
    )
    .fetch_all(pool)
    .await
    .unwrap();
    let mut counts = BTreeMap::new();
    for table in tables {
        let sql = format!("SELECT COUNT(*) FROM \"{table}\"");
        let rows = count(pool, &sql).await;
        counts.insert(table, rows);
    }
    counts
}

fn assert_vocabulary<T>(all: &[T], as_str: fn(T) -> &'static str)
where
    T: Copy + std::fmt::Debug + PartialEq + serde::Serialize + std::str::FromStr,
    T::Err: std::fmt::Debug + Into<SupervisorError>,
{
    for value in all {
        let text = as_str(*value);
        assert_eq!(text.parse::<T>().unwrap(), *value);
        assert_eq!(
            serde_json::to_value(value).unwrap(),
            serde_json::Value::String(text.to_owned())
        );
    }
}

#[tokio::test]
async fn an_old_schema_upgrades_keeping_every_row_and_scheduling_nothing() {
    let pool = bare_memory_pool().await;
    Migrator::new(SchemaUpTo(OLD_SCHEMA_VERSION))
        .await
        .unwrap()
        .run(&pool)
        .await
        .unwrap();
    let fixture_rows = [
        "INSERT INTO lanes(key, title, lead_session_key, cwd, session_key, omo_thread_id, status,
                done_signals, last_activity_at)
         VALUES('old-working', 'Working', 'lead', '/tmp', 'lead', 'pane-1', 'working', 'file a',
                '2026-10-20T00:00:00Z')",
        "INSERT INTO lanes(key, title, lead_session_key, cwd, session_key, status, done_signals,
                last_activity_at)
         VALUES('old-queued', 'Queued', 'lead', '/tmp', 'lead', 'queued', 'file b',
                '2026-10-20T00:00:00Z')",
        "INSERT INTO lanes(key, title, lead_session_key, cwd, session_key, status, done_signals,
                last_activity_at)
         VALUES('old-blocked', 'Blocked', 'lead', '/tmp', 'lead', 'blocked', 'file c',
                '2026-10-20T00:00:00Z')",
        "INSERT INTO lanes(key, title, lead_session_key, cwd, session_key, status, done_signals,
                last_activity_at)
         VALUES('old-closed', 'Closed', 'lead', '/tmp', 'lead', 'closed', 'file d',
                '2026-10-20T00:00:00Z')",
        "INSERT INTO lanes(key, title, lead_session_key, cwd, session_key, status, done_signals,
                last_activity_at)
         VALUES('old-failed', 'Failed', 'lead', '/tmp', 'lead', 'failed', 'file e',
                '2026-10-20T00:00:00Z')",
        "INSERT INTO lane_history(lane_key, at, from_status, to_status, reason)
         VALUES('old-working', '2026-10-20T00:00:00Z', 'queued', 'working', 'launched')",
        "INSERT INTO lane_goal(lane_key, mode, turn_limit, turns_used, revision, updated_at)
         VALUES('old-working', 'full', 20, 3, 2, '2026-10-20T00:00:00Z')",
        r#"INSERT INTO lane_goal_requirements(lane_key, req_id, text, verifier, status,
                evidence_json, updated_at)
         VALUES('old-working', 'r1', 'tests pass', 'cargo test', 'met', '["sig:0"]',
                '2026-10-20T00:00:00Z')"#,
        "INSERT INTO lane_goal_revisions(lane_key, change_json, instruction_quote, state,
                created_at)
         VALUES('old-working', '{}', 'use DONE', 'accepted', '2026-10-20T00:00:00Z')",
        "INSERT INTO lane_turns(lane_key, seq, origin, text_excerpt, at)
         VALUES('old-working', 1, 'submitted_request', 'do it', '2026-10-20T00:00:00Z')",
        "INSERT INTO lane_goal(lane_key, mode, updated_at)
         VALUES('old-failed', 'supervised', '2026-10-20T00:00:00Z')",
        "INSERT INTO lane_goal_requirements(lane_key, req_id, text, verifier, status,
                evidence_json, updated_at)
         VALUES('old-failed', 'r1', 'ship it', 'git log', 'pending', '[]',
                '2026-10-20T00:00:00Z')",
    ];
    for sql in fixture_rows {
        sqlx::query(sql).execute(&pool).await.unwrap();
    }
    type LaneRow = (String, String, Option<String>, String);
    let lanes_sql = "SELECT key, status, omo_thread_id, updated_at FROM lanes ORDER BY key";
    let lanes_before: Vec<LaneRow> = sqlx::query_as(lanes_sql).fetch_all(&pool).await.unwrap();
    let contract_before = contract_of(&pool, "old-working").await.unwrap();
    assert!(contract_before.is_some());
    let before = row_counts(&pool).await;
    let sequences_before = sequences(&pool).await;
    for table in SUPERVISOR_TABLES {
        assert!(
            !before.contains_key(*table),
            "{table} predates its migration"
        );
    }

    ferryx_hub::storage::migrate(&pool).await.unwrap();

    assert_eq!(
        sequences_of(&pool, &sequences_before).await,
        sequences_before
    );
    let after = row_counts(&pool).await;
    for (table, rows) in &before {
        if is_gone(table) {
            continue;
        }
        assert_eq!(after.get(table), Some(rows), "{table} lost or gained rows");
    }
    for table in SUPERVISOR_TABLES {
        assert_eq!(after.get(*table), Some(&0), "{table} must start empty");
    }
    let applied = count(
        &pool,
        &format!(
            "SELECT COUNT(*) FROM _sqlx_migrations WHERE version = {SUPERVISOR_SCHEMA_VERSION} \
             AND success = 1"
        ),
    )
    .await;
    assert_eq!(applied, 1);
    let lanes_after: Vec<LaneRow> = sqlx::query_as(lanes_sql).fetch_all(&pool).await.unwrap();
    assert_eq!(lanes_after, lanes_before, "legacy lanes stay historical");
    assert_eq!(
        contract_of(&pool, "old-working").await.unwrap(),
        contract_before
    );
    assert_eq!(ready_intents(&pool).await, 0);
    assert!(ready_dispatches(&pool, 100).await.unwrap().is_empty());
    let due = Utc::now() + chrono::Duration::days(1);
    assert!(pending_wakes(&pool, due, 100).await.unwrap().is_empty());

    ferryx_hub::storage::migrate(&pool).await.unwrap();
    assert_eq!(
        row_counts(&pool).await,
        after,
        "re-running migrations is a no-op"
    );
}

#[tokio::test]
async fn a_replayed_admission_key_returns_the_same_receipt() {
    let fixture = fixture().await;
    let pool = &fixture.pool;
    let first = admit_request(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        &request(&fixture, "msg-1", BODY),
    )
    .await
    .unwrap();
    assert!(!first.duplicate);
    let replay = admit_request(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        &request(&fixture, "msg-1", BODY),
    )
    .await
    .unwrap();
    assert!(replay.duplicate);
    assert_eq!(replay.receipt, first.receipt);
    assert_eq!(admission_rows(pool).await, [1; 7]);
    assert_eq!(ready_intents(pool).await, 1);

    let receipt = &first.receipt;
    let goal = goal_of(pool, &receipt.goal_id).await.unwrap().unwrap();
    assert_eq!(goal.run_state, RunState::Ready);
    assert_eq!(goal.revision, 1);
    assert_eq!(goal.lane_key, receipt.lane_key);
    assert_eq!(goal.supervisor_id, fixture.identity.supervisor_id);
    assert_eq!(goal.project_id, fixture.project.project_id);
    let contract = contract_of(pool, &receipt.lane_key).await.unwrap().unwrap();
    assert_eq!(contract.mode, GoalMode::Full);
    assert_eq!(contract.turn_limit, DEFAULT_TURN_LIMIT);
    assert_eq!(contract.requirements.len(), 1);
    let binding = execution_binding_of(pool, &receipt.goal_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        (binding.kind, binding.host_id.as_str(), binding.generation),
        (ExecutionKind::Pty, HOST, 1)
    );
    assert_eq!(binding.provider_session_id, None);
    let (status, pane): (String, Option<String>) =
        sqlx::query_as("SELECT status, omo_thread_id FROM lanes WHERE key = ?")
            .bind(&receipt.lane_key)
            .fetch_one(pool)
            .await
            .unwrap();
    assert_eq!(status, "queued", "the lane is projected, not driven");
    assert_eq!(pane, None, "the typed binding never reuses omo_thread_id");
    let ready = ready_dispatches(pool, 10).await.unwrap();
    assert_eq!(ready.len(), 1);
    assert_eq!(ready[0].request_id, receipt.dispatch_request_id);
    assert_eq!(
        (
            ready[0].goal_revision,
            ready[0].ordinal,
            ready[0].generation
        ),
        (1, 1, 1)
    );
    assert_eq!(ready[0].instruction, BODY);

    let mut other_adapter = request(&fixture, "msg-1", BODY);
    other_adapter.source_adapter = ChannelProvider::DESKTOP;
    let distinct = admit_request(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        &other_adapter,
    )
    .await
    .unwrap();
    assert!(!distinct.duplicate, "the key is adapter plus message id");
    assert_ne!(distinct.receipt.goal_id, receipt.goal_id);

    assert_eq!(
        ensure_identity(pool, OWNER).await.unwrap(),
        fixture.identity
    );
    assert_eq!(fixture.identity.memory_name, MEMORY_NAME);
}

#[tokio::test]
async fn a_changed_body_under_the_same_key_conflicts_without_new_work() {
    let fixture = fixture().await;
    let pool = &fixture.pool;
    let first = admit(&fixture, "msg-1").await;
    let error = admit_request(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        &request(&fixture, "msg-1", "Use DONE instead of READY."),
    )
    .await
    .unwrap_err();
    assert_eq!(error.code(), "REQUEST_CONFLICT", "{error}");
    assert!(matches!(
        &error,
        SupervisorError::RequestBodyChanged { goal_id, revision: 1, .. } if *goal_id == first.goal_id
    ));
    assert_eq!(admission_rows(pool).await, [1; 7]);
    assert_eq!(ready_intents(pool).await, 1);
}

#[tokio::test]
async fn a_stale_revision_is_a_revision_conflict_and_changes_nothing() {
    let fixture = fixture().await;
    let pool = &fixture.pool;
    let admitted = admit(&fixture, "msg-1").await;
    let goal_id = admitted.goal_id.as_str();
    work::correct(pool, goal_id, 1, "Use READY twice.").await;
    assert_eq!(state_of(pool, goal_id).await, (RunState::Ready, 2));
    assert_eq!(
        ready_intents(pool).await,
        1,
        "the revision-1 intent is superseded"
    );

    assert_eq!(
        refused(pool, goal_id, Command::Pause { revision: 1 }).await,
        Refusal::Stale
    );
    let cancel = Command::Cancel {
        revision: 1,
        cause: ferryx_hub_work::CancelCause::Owner,
        cancelled_with: Vec::new(),
    };
    assert_eq!(refused(pool, goal_id, cancel).await, Refusal::Stale);
    let stale = Command::Correct {
        revision: 1,
        text: "Use DONE".to_owned(),
    };
    assert_eq!(refused(pool, goal_id, stale).await, Refusal::Stale);
    assert_eq!(state_of(pool, goal_id).await, (RunState::Ready, 2));

    let corrected = work::correct(pool, goal_id, 2, "Use DONE instead of READY.").await;
    assert_eq!(
        ready_intents(pool).await,
        1,
        "a goal holds one unsent intent"
    );
    work::claim(pool, goal_id).await;
    assert_eq!(dispatch_state(pool, &corrected).await, "claimed");
    assert_eq!(state_of(pool, goal_id).await.0, RunState::Dispatching);
    let second = Command::Claim {
        run_id: "second".to_owned(),
        harness_id: String::new(),
        account_id: String::new(),
    };
    assert_eq!(refused(pool, goal_id, second).await, Refusal::Stale);
}

#[tokio::test]
async fn a_failed_admission_rolls_back_every_row_and_leaves_no_ready_intent() {
    let fixture = fixture().await;
    let pool = &fixture.pool;
    // Interrupts admission at its last write, after the lane, contract, goal, binding and
    // request rows were written inside the transaction.
    sqlx::query(
        "CREATE TRIGGER interrupt_dispatch BEFORE INSERT ON supervisor_dispatches
         BEGIN SELECT RAISE(ABORT, 'injected interruption'); END",
    )
    .execute(pool)
    .await
    .unwrap();
    for _ in 0..2 {
        let error = admit_request(
            pool,
            &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
            &request(&fixture, "msg-1", BODY),
        )
        .await
        .unwrap_err();
        assert!(matches!(error, SupervisorError::Sql(_)), "{error}");
        assert!(
            error.to_string().contains("injected interruption"),
            "{error}"
        );
        assert_eq!(admission_rows(pool).await, [0; 7], "no half contract");
        assert_eq!(ready_intents(pool).await, 0);
    }
    sqlx::query("DROP TRIGGER interrupt_dispatch")
        .execute(pool)
        .await
        .unwrap();
    let admitted = admit_request(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        &request(&fixture, "msg-1", BODY),
    )
    .await
    .unwrap();
    assert!(
        !admitted.duplicate,
        "the rolled-back attempts left no dedupe row"
    );
    assert_eq!(admission_rows(pool).await, [1; 7]);
    assert_eq!(ready_intents(pool).await, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_admissions_of_one_request_write_exactly_one_row() {
    let (pool, dir) = file_pool().await;
    let fixture = fixture_on(pool).await;
    let race = request(&fixture, "msg-race", BODY);
    let admitters: Vec<_> = (0..8)
        .map(|_| {
            let pool = fixture.pool.clone();
            let race = race.clone();
            tokio::spawn(async move {
                admit_request(
                    &pool,
                    &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
                    &race,
                )
                .await
            })
        })
        .collect();
    let mut admissions = Vec::new();
    for admitter in admitters {
        admissions.push(admitter.await.unwrap().unwrap());
    }
    assert_eq!(
        admissions
            .iter()
            .filter(|admission| !admission.duplicate)
            .count(),
        1
    );
    assert!(admissions
        .iter()
        .all(|admission| admission.receipt == admissions[0].receipt));
    assert_eq!(admission_rows(&fixture.pool).await, [1; 7]);
    assert_eq!(ready_intents(&fixture.pool).await, 1);

    // Two writers decided against the same revision: exactly one wins.
    let goal_id = admissions[0].receipt.goal_id.clone();
    let writers: Vec<_> = (0..2)
        .map(|_| {
            let pool = fixture.pool.clone();
            let goal_id = goal_id.clone();
            tokio::spawn(async move {
                let correction = Command::Correct {
                    revision: 1,
                    text: "Use DONE".to_owned(),
                };
                work::try_command(&pool, &goal_id, correction).await
            })
        })
        .collect();
    let mut wins = 0;
    for writer in writers {
        wins += usize::from(writer.await.unwrap().is_ok());
    }
    assert_eq!(wins, 1);
    assert_eq!(state_of(&fixture.pool, &goal_id).await.1, 2);

    fixture.pool.close().await;
    tokio::fs::remove_dir_all(&dir).await.unwrap();
}

#[tokio::test]
async fn unknown_vocabulary_and_malformed_input_are_refused() {
    assert_vocabulary(RunState::ALL, RunState::as_str);
    let providers: Vec<ChannelProvider> = ChannelProvider::all().collect();
    assert_vocabulary(&providers, ChannelProvider::as_str);
    assert_vocabulary(ExecutionKind::ALL, ExecutionKind::as_str);
    assert_vocabulary(DispatchState::ALL, DispatchState::as_str);
    assert_vocabulary(WaitKind::ALL, WaitKind::as_str);
    assert_vocabulary(WaitState::ALL, WaitState::as_str);
    assert_vocabulary(WaitOutcome::ALL, WaitOutcome::as_str);
    assert_vocabulary(WakeCause::ALL, WakeCause::as_str);
    let states: Vec<&str> = RunState::ALL.iter().map(|state| state.as_str()).collect();
    assert_eq!(
        states,
        [
            "ready",
            "dispatching",
            "running",
            "waiting_children",
            "waiting_event",
            "awaiting_owner",
            "verifying",
            "completed",
            "paused",
            "degraded",
            "delivery_uncertain",
            "cancelled",
        ]
    );
    let unknown = "done".parse::<RunState>().unwrap_err();
    assert_eq!(unknown.code(), "INVALID_REQUEST");
    assert!(matches!(
        unknown,
        SupervisorError::Unknown { kind: "run state", ref value } if value == "done"
    ));
    assert!("email".parse::<ChannelProvider>().is_err());
    assert!("ssh".parse::<ExecutionKind>().is_err());
    assert!(serde_json::from_str::<RunState>("\"done\"").is_err());

    let fixture = fixture().await;
    let pool = &fixture.pool;
    let admitted = admit(&fixture, "msg-1").await;
    for sql in [
        "UPDATE supervisor_goals SET run_state = 'done'",
        "UPDATE supervisor_execution_bindings SET kind = 'ssh'",
        "UPDATE supervisor_dispatches SET state = 'sent'",
    ] {
        assert!(sqlx::query(sql).execute(pool).await.is_err(), "{sql}");
    }

    let padded = request(&fixture, " msg-2", BODY);
    let mut not_uuid = request(&fixture, "msg-3", BODY);
    not_uuid.project_id = "not-a-uuid".into();
    let mut empty = request(&fixture, "msg-4", BODY);
    empty.requirements.clear();
    let mut blank = request(&fixture, "msg-5", "   ");
    blank.instruction = BODY.into();
    let mut unmapped = request(&fixture, "msg-6", BODY);
    unmapped.target.host_id = "host-without-checkout".into();
    let mut intruder = request(&fixture, "msg-7", BODY);
    intruder.owner_principal = STRANGER.into();
    for (bad, code) in [
        (padded, "INVALID_REQUEST"),
        (not_uuid, "INVALID_REQUEST"),
        (empty, "INVALID_REQUEST"),
        (blank, "INVALID_REQUEST"),
        (unmapped, "NOT_FOUND"),
        (intruder, "CROSS_OWNER"),
    ] {
        let error = admit_request(
            pool,
            &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
            &bad,
        )
        .await
        .unwrap_err();
        assert_eq!(error.code(), code, "{error}");
    }
    assert_eq!(admission_rows(pool).await, [1; 7]);

    let goal_id = admitted.goal_id.as_str();
    let passed = Command::CheckPassed {
        request_revision: 1,
        evidence_id: "evidence".to_owned(),
    };
    assert_eq!(
        refused(pool, goal_id, passed).await,
        Refusal::InvalidPhase(Phase::Queued)
    );
    let cancel = Command::Cancel {
        revision: 1,
        cause: ferryx_hub_work::CancelCause::Owner,
        cancelled_with: Vec::new(),
    };
    work::command(pool, goal_id, cancel).await;
    assert_eq!(state_of(pool, goal_id).await, (RunState::Cancelled, 2));
    assert_eq!(
        ready_intents(pool).await,
        0,
        "cancelling supersedes the unsent intent"
    );
    assert_eq!(
        refused(pool, goal_id, Command::Resume { revision: 2 }).await,
        Refusal::InvalidPhase(Phase::Cancelled)
    );
    let late = Command::Correct {
        revision: 2,
        text: "too late".to_owned(),
    };
    assert_eq!(
        refused(pool, goal_id, late).await,
        Refusal::InvalidPhase(Phase::Cancelled)
    );
}

#[tokio::test]
async fn waits_refuse_self_cycles_and_cross_owner_links_and_wake_once() {
    let fixture = fixture().await;
    let pool = &fixture.pool;
    let a = admit(&fixture, "msg-a").await.goal_id;
    let b = admit(&fixture, "msg-b").await.goal_id;
    let c = admit(&fixture, "msg-c").await.goal_id;

    let self_wait = add_wait(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        &a,
        &WaitTarget::ChildGoal(a.clone()),
    )
    .await
    .unwrap_err();
    assert!(matches!(self_wait, SupervisorError::SelfWait(_)));
    let a_on_b = add_wait(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        &a,
        &WaitTarget::ChildGoal(b.clone()),
    )
    .await
    .unwrap();
    let a_on_c = add_wait(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        &a,
        &WaitTarget::ChildGoal(c.clone()),
    )
    .await
    .unwrap();
    add_wait(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        &b,
        &WaitTarget::ChildGoal(c.clone()),
    )
    .await
    .unwrap();
    let cycle = add_wait(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        &c,
        &WaitTarget::ChildGoal(a.clone()),
    )
    .await
    .unwrap_err();
    assert!(
        matches!(cycle, SupervisorError::WaitCycle { .. }),
        "{cycle}"
    );
    assert_eq!(cycle.code(), "WAIT_CYCLE");
    let event_wait = add_wait(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        &c,
        &WaitTarget::ExternalEvent("ci:main".into()),
    )
    .await
    .unwrap();
    assert_eq!(event_wait.kind, WaitKind::ExternalEvent);

    let stranger = ensure_identity(pool, STRANGER).await.unwrap();
    assert_ne!(stranger.supervisor_id, fixture.identity.supervisor_id);
    let theirs_project = create_project(
        pool,
        &stranger.supervisor_id,
        "theirs",
        "github.com/example/theirs",
    )
    .await
    .unwrap();
    bind_project_host(
        pool,
        &theirs_project.project_id,
        HOST,
        "/home/stranger/theirs/.git",
    )
    .await
    .unwrap();
    let mut theirs = request(&fixture, "msg-d", BODY);
    theirs.supervisor_id = stranger.supervisor_id.clone();
    theirs.owner_principal = STRANGER.into();
    theirs.project_id = theirs_project.project_id.clone();
    let d = admit_request(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        &theirs,
    )
    .await
    .unwrap()
    .receipt
    .goal_id;
    let cross = add_wait(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        &a,
        &WaitTarget::ChildGoal(d.clone()),
    )
    .await
    .unwrap_err();
    assert_eq!(cross.code(), "CROSS_OWNER", "{cross}");
    let mut borrowed_project = theirs.clone();
    borrowed_project.source_message_id = "msg-e".into();
    borrowed_project.project_id = fixture.project.project_id.clone();
    assert_eq!(
        admit_request(
            pool,
            &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
            &borrowed_project
        )
        .await
        .unwrap_err()
        .code(),
        "CROSS_OWNER"
    );
    assert_eq!(waits_of(pool, &a).await.unwrap().len(), 2);

    let satisfied = record_wait_event(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        &a_on_b.wait_id,
        "evt-1",
        WaitOutcome::Satisfied,
        &["sig:0".to_owned()],
    )
    .await
    .unwrap();
    assert!(satisfied.inserted);
    assert_eq!(satisfied.wait.state, WaitState::Satisfied);
    let replay = record_wait_event(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        &a_on_b.wait_id,
        "evt-1",
        WaitOutcome::Satisfied,
        &[],
    )
    .await
    .unwrap();
    assert!(!replay.inserted);
    let progress = record_wait_event(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        &a_on_c.wait_id,
        "evt-2",
        WaitOutcome::Progress,
        &[],
    )
    .await
    .unwrap();
    assert!(progress.inserted);
    assert_eq!(progress.wait.state, WaitState::Pending);
    let failed = record_wait_event(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        &a_on_c.wait_id,
        "evt-3",
        WaitOutcome::Failed,
        &[],
    )
    .await
    .unwrap();
    assert_eq!(failed.wait.state, WaitState::Failed);
    let held: String =
        sqlx::query_scalar("SELECT run_state FROM supervisor_goals WHERE goal_id = ?")
            .bind(&a)
            .fetch_one(pool)
            .await
            .unwrap();
    assert_eq!(held, "awaiting_owner", "a failed dependency asks the owner");
    assert_eq!(
        count(pool, "SELECT COUNT(*) FROM supervisor_wait_events").await,
        3
    );

    let due = Utc::now() + chrono::Duration::seconds(1);
    let pending = pending_wakes(pool, due, 10).await.unwrap();
    assert!(pending.is_empty(), "a dependency is a block, not a wake");

    let report = enqueue_wake(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        &b,
        WakeCause::Report,
        "report-1",
        Utc::now(),
    )
    .await
    .unwrap();
    let again = enqueue_wake(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        &b,
        WakeCause::Report,
        "report-1",
        Utc::now(),
    )
    .await
    .unwrap();
    assert_eq!(report, again, "a replayed wake collapses onto its row");
    assert!(consume_wake(pool, report.id).await.unwrap());
    assert!(
        !consume_wake(pool, report.id).await.unwrap(),
        "a wake is consumed once"
    );
}

#[tokio::test]
async fn dispatch_receipts_keep_claimed_started_and_settled_apart() {
    let fixture = fixture().await;
    let pool = &fixture.pool;
    let admitted = admit(&fixture, "msg-1").await;
    let goal_id = admitted.goal_id.as_str();
    let request_id = admitted.dispatch_request_id.as_str();
    let attempt = work::claim(pool, goal_id).await;

    assert_eq!(
        refused(pool, goal_id, ended(&attempt)).await,
        Refusal::InvalidPhase(Phase::Sending)
    );
    assert_eq!(dispatch_state(pool, request_id).await, "claimed");
    let mut other_run = attempt.clone();
    other_run.run_id = "run-other".to_owned();
    assert_eq!(
        refused(pool, goal_id, started_as(&other_run, "pane-7")).await,
        Refusal::Stale
    );

    work::command(pool, goal_id, started_as(&attempt, "pane-7")).await;
    assert_eq!(dispatch_state(pool, request_id).await, "started");
    let binding = execution_binding_of(pool, goal_id).await.unwrap().unwrap();
    assert_eq!(binding.provider_session_id.as_deref(), Some("pane-7"));
    assert_eq!(
        refused(pool, goal_id, started_as(&attempt, "pane-7")).await,
        Refusal::InvalidPhase(Phase::Running)
    );
    assert_eq!(
        refused(pool, goal_id, ended(&other_run)).await,
        Refusal::Stale
    );

    work::command(pool, goal_id, ended(&attempt)).await;
    assert_eq!(dispatch_state(pool, request_id).await, "settled");
    assert_eq!(state_of(pool, goal_id).await, (RunState::Verifying, 1));
    assert_eq!(
        refused(pool, goal_id, ended(&attempt)).await,
        Refusal::InvalidPhase(Phase::Checking)
    );
}

#[tokio::test]
async fn an_owner_pause_fences_stale_commands_and_blocks_dispatch() {
    let fixture = fixture().await;
    let pool = &fixture.pool;
    let admitted = admit(&fixture, "msg-1").await;
    let goal_id = admitted.goal_id.as_str();
    work::command(pool, goal_id, Command::Pause { revision: 1 }).await;
    assert_eq!(state_of(pool, goal_id).await, (RunState::Paused, 2));

    // Decisions made before the pause, against revision 1.
    assert_eq!(
        refused(pool, goal_id, Command::Pause { revision: 1 }).await,
        Refusal::Stale
    );
    assert_eq!(
        refused(pool, goal_id, Command::Resume { revision: 1 }).await,
        Refusal::Stale
    );
    let claim = || Command::Claim {
        run_id: "while-paused".to_owned(),
        harness_id: String::new(),
        account_id: String::new(),
    };
    assert_eq!(refused(pool, goal_id, claim()).await, Refusal::Blocked);

    work::command(pool, goal_id, Command::Resume { revision: 2 }).await;
    assert_eq!(state_of(pool, goal_id).await.0, RunState::Ready);
    work::claim(pool, goal_id).await;
    assert_eq!(refused(pool, goal_id, claim()).await, Refusal::Stale);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_commands_at_one_revision_have_one_winner() {
    let (pool, dir) = file_pool().await;
    let fixture = fixture_on(pool).await;
    let goal_id = admit(&fixture, "msg-1").await.goal_id;
    let race = |commands: [Command; 2]| {
        let tasks = commands.map(|command| {
            let pool = fixture.pool.clone();
            let goal_id = goal_id.clone();
            tokio::spawn(async move { work::try_command(&pool, &goal_id, command).await.is_ok() })
        });
        async move {
            let mut winners = 0;
            for task in tasks {
                winners += usize::from(task.await.unwrap());
            }
            winners
        }
    };

    // Two owner commands decided against revision 1.
    let correct = Command::Correct {
        revision: 1,
        text: "Use DONE.".to_owned(),
    };
    assert_eq!(race([Command::Pause { revision: 1 }, correct]).await, 1);
    assert_eq!(state_of(&fixture.pool, &goal_id).await.1, 2);

    let paused = state_of(&fixture.pool, &goal_id).await.0 == RunState::Paused;
    if paused {
        work::command(&fixture.pool, &goal_id, Command::Resume { revision: 2 }).await;
    }
    // Two claimers of the one ready request: the phase is the fence.
    let claim = |run: &str| Command::Claim {
        run_id: run.to_owned(),
        harness_id: String::new(),
        account_id: String::new(),
    };
    assert_eq!(race([claim("first"), claim("second")]).await, 1);

    fixture.pool.close().await;
    tokio::fs::remove_dir_all(&dir).await.unwrap();
}

#[tokio::test]
async fn an_uncertain_dispatch_reconciles_to_the_run_that_happened() {
    let fixture = fixture().await;
    let pool = &fixture.pool;
    let admitted = admit(&fixture, "msg-1").await;
    let goal_id = admitted.goal_id.as_str();
    let request_id = admitted.dispatch_request_id.as_str();
    let attempt = work::claim(pool, goal_id).await;
    work::command(pool, goal_id, unknown(&attempt)).await;
    assert_eq!(dispatch_state(pool, request_id).await, "uncertain");

    // A late receipt must name this attempt's generation.
    let mut wrong_generation = attempt.clone();
    wrong_generation.generation += 1;
    assert_eq!(
        refused(pool, goal_id, started_as(&wrong_generation, "pane-7")).await,
        Refusal::Stale
    );

    work::command(pool, goal_id, started_as(&attempt, "pane-7")).await;
    assert_eq!(state_of(pool, goal_id).await.0, RunState::Running);
    assert_eq!(dispatch_state(pool, request_id).await, "started");
    work::command(pool, goal_id, ended(&attempt)).await;
    let facts: (Option<String>, Option<String>, Option<String>) = sqlx::query_as(
        "SELECT started_at, settled_at, uncertain_at FROM supervisor_dispatches
         WHERE request_id = ?",
    )
    .bind(request_id)
    .fetch_one(pool)
    .await
    .unwrap();
    assert!(facts.0.is_some() && facts.1.is_some() && facts.2.is_some());
    assert_eq!(ready_intents(pool).await, 0, "reconciliation never resends");
}

#[tokio::test]
async fn a_goal_owner_is_pinned_to_its_supervisor_identity() {
    let fixture = fixture().await;
    let pool = &fixture.pool;
    let admitted = admit(&fixture, "msg-1").await;
    ensure_identity(pool, STRANGER).await.unwrap();
    for sql in [
        "UPDATE supervisor_goals SET owner_principal = ?",
        "UPDATE supervisor_requests SET owner_principal = ?",
    ] {
        let refused = sqlx::query(sql).bind(STRANGER).execute(pool).await;
        assert!(refused.is_err(), "{sql}");
    }
    let foreign_binding = sqlx::query(
        "INSERT INTO supervisor_channel_bindings(binding_id, supervisor_id, provider, channel_id,
                owner_principal, created_at, updated_at)
         VALUES(?, ?, 'slack', 'C1', ?, 't', 't')",
    )
    .bind(uuid::Uuid::new_v4().to_string())
    .bind(&fixture.identity.supervisor_id)
    .bind(STRANGER)
    .execute(pool)
    .await;
    assert!(foreign_binding.is_err());

    let address = ChannelAddress {
        provider: ferryx_hub::chat::slack::PROVIDER,
        workspace_id: "T1".into(),
        account_id: "B1".into(),
        channel_id: "D1".into(),
        thread_id: String::new(),
        owner_principal: OWNER.into(),
    };
    let binding = bind_channel(
        pool,
        &fixture.identity.supervisor_id,
        &address,
        Some(&fixture.project.project_id),
        Some(&admitted.goal_id),
    )
    .await
    .unwrap();
    assert_eq!(binding.address.owner_principal, OWNER);
    let owner: String =
        sqlx::query_scalar("SELECT owner_principal FROM supervisor_goals WHERE goal_id = ?")
            .bind(&admitted.goal_id)
            .fetch_one(pool)
            .await
            .unwrap();
    assert_eq!(owner, OWNER);
}

/// Rows per table naming `principal`, for every table with an `owner_principal` column.
async fn principal_rows(pool: &SqlitePool, principal: &str) -> BTreeMap<String, i64> {
    let tables: Vec<String> = sqlx::query_scalar(
        "SELECT m.name FROM sqlite_master m, pragma_table_info(m.name) c
          WHERE m.type = 'table' AND c.name = 'owner_principal' ORDER BY m.name",
    )
    .fetch_all(pool)
    .await
    .unwrap();
    let mut rows = BTreeMap::new();
    for table in tables {
        let sql = format!("SELECT COUNT(*) FROM \"{table}\" WHERE owner_principal = ?");
        let named: i64 = sqlx::query_scalar(&sql)
            .bind(principal)
            .fetch_one(pool)
            .await
            .unwrap();
        rows.insert(table, named);
    }
    rows
}

/// Setup creates `local:<account>` while the hub does not know its Slack owner. Once it does,
/// the one identity moves to `slack:<team>:<user>` with every row that names it and keeps its
/// supervisor id. A completed goal whose lane was reopened (an update the 0067 trigger refuses)
/// does not stop the move, the trigger is back afterwards, and a second run changes nothing.
#[tokio::test]
async fn a_local_owner_moves_to_the_slack_owner_with_every_row_that_names_it() {
    const LOCAL: &str = "local:tester";
    let memory = ferryx_hub::storage::memory().await.unwrap();
    let fixture = fixture_of(memory, LOCAL).await;
    let pool = &fixture.pool;
    ferryx_hub_work::testkit::admit_as(pool, "msg-1", |request| {
        request.project_id.clone_from(&fixture.project.project_id);
    })
    .await
    .unwrap();
    let address = ChannelAddress {
        provider: ferryx_hub::chat::slack::PROVIDER,
        workspace_id: "T1".into(),
        account_id: "B1".into(),
        channel_id: "C1".into(),
        thread_id: "100.1".into(),
        owner_principal: LOCAL.into(),
    };
    bind_channel(pool, &fixture.identity.supervisor_id, &address, None, None)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO secretary_jobs(job_id, kind, owner_principal, origin_adapter,
                origin_message_id, title, spec_json, state, created_at, updated_at)
         VALUES('job-1', 'remind', ?, 'slack', 'C1/100.1', 'Call back', '{}', 'active', 't', 't')",
    )
    .bind(LOCAL)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO supervisor_memory_sources(source_id, supervisor_id, owner_principal,
                source_adapter, source_message_id, action, body, body_sha256, state,
                created_at, updated_at)
         VALUES('src-1', ?, ?, 'slack', 'C1/100.2', 'ingest', 'prefer short replies', ?,
                'ingested', 't', 't')",
    )
    .bind(&fixture.identity.supervisor_id)
    .bind(LOCAL)
    .bind("0".repeat(64))
    .execute(pool)
    .await
    .unwrap();
    let triggers = "SELECT COUNT(*) FROM sqlite_master WHERE type = 'trigger'";
    let trigger_count = count(pool, triggers).await;
    let before = principal_rows(pool, LOCAL).await;
    for table in [
        "supervisor_identity",
        "supervisor_goals",
        "supervisor_requests",
        "supervisor_channel_bindings",
        "supervisor_memory_sources",
        "secretary_jobs",
    ] {
        assert_eq!(before[table], 1, "{table}");
    }

    let moved = rekey_local_owner(pool, Some("T1"), Some("U-owner"))
        .await
        .unwrap()
        .expect("the local owner moves to the Slack owner");
    assert_eq!(moved.supervisor_id, fixture.identity.supervisor_id);
    assert_eq!(moved.owner_principal, OWNER);
    assert_eq!(moved.created_at, fixture.identity.created_at);
    assert_eq!(identities(pool).await.unwrap(), vec![moved.clone()]);
    assert!(
        principal_rows(pool, LOCAL)
            .await
            .values()
            .all(|rows| *rows == 0),
        "no row names the local owner any more"
    );
    assert_eq!(
        principal_rows(pool, OWNER).await,
        before,
        "every row moved, none was added or lost"
    );
    assert!(sqlx::query("PRAGMA foreign_key_check")
        .fetch_all(pool)
        .await
        .unwrap()
        .is_empty());
    assert_eq!(count(pool, triggers).await, trigger_count);

    assert_eq!(
        rekey_local_owner(pool, Some("T1"), Some("U-owner"))
            .await
            .unwrap(),
        None
    );
    assert_eq!(
        rekey_local_owner(pool, Some("T2"), Some("U-other"))
            .await
            .unwrap(),
        None,
        "a Slack owner never moves"
    );
    assert_eq!(identities(pool).await.unwrap(), vec![moved]);
    assert_eq!(principal_rows(pool, OWNER).await, before);
}

/// Nothing moves without both halves of the Slack owner, from a Slack identity, or when the
/// installation has more than one identity.
#[tokio::test]
async fn an_owner_moves_only_from_the_one_local_identity_to_a_known_slack_owner() {
    let memory = ferryx_hub::storage::memory().await.unwrap();
    let local = fixture_of(memory, "local:tester").await;
    for (team, user) in [
        (None, Some("U-owner")),
        (Some("T1"), None),
        (Some(" "), Some("U-owner")),
        (None, None),
    ] {
        assert_eq!(
            rekey_local_owner(&local.pool, team, user).await.unwrap(),
            None,
            "{team:?} {user:?}"
        );
    }
    assert_eq!(
        identities(&local.pool).await.unwrap(),
        vec![local.identity.clone()]
    );

    let slack = fixture().await;
    assert_eq!(
        rekey_local_owner(&slack.pool, Some("T1"), Some("U-other"))
            .await
            .unwrap(),
        None
    );
    assert_eq!(identities(&slack.pool).await.unwrap(), vec![slack.identity]);

    ensure_identity(&local.pool, STRANGER).await.unwrap();
    assert_eq!(
        rekey_local_owner(&local.pool, Some("T1"), Some("U-owner"))
            .await
            .unwrap(),
        None,
        "two identities: neither moves"
    );
}

#[tokio::test]
async fn a_late_receipt_of_a_resent_dispatch_leaves_the_newer_run_live() {
    let fixture = fixture().await;
    let pool = &fixture.pool;
    let admitted = admit(&fixture, "msg-1").await;
    let goal_id = admitted.goal_id.as_str();
    let r1 = admitted.dispatch_request_id.as_str();
    let first = work::claim(pool, goal_id).await;
    work::command(pool, goal_id, unknown(&first)).await;
    assert_eq!(state_of(pool, goal_id).await.0, RunState::DeliveryUncertain);
    resend(pool, goal_id).await;
    let second = work::claim(pool, goal_id).await;
    assert_ne!(second.request, first.request, "a resend is a new request");
    work::command(pool, goal_id, started_as(&second, "S1")).await;

    assert_eq!(
        refused(pool, goal_id, started_as(&first, "S1")).await,
        Refusal::InvalidPhase(Phase::Running)
    );
    assert_eq!(refused(pool, goal_id, ended(&first)).await, Refusal::Stale);
    assert_ne!(dispatch_state(pool, r1).await, "started");
    assert!(live(pool, goal_id).await);

    work::command(pool, goal_id, ended(&second)).await;
    assert!(!live(pool, goal_id).await);
}

#[tokio::test]
async fn a_live_run_resumes_to_running_and_refuses_new_claims() {
    let fixture = fixture().await;
    let pool = &fixture.pool;
    let goal_id = admit(&fixture, "msg-1").await.goal_id;
    let attempt = work::claim(pool, &goal_id).await;
    work::command(pool, &goal_id, started_as(&attempt, "S1")).await;
    work::command(pool, &goal_id, Command::Pause { revision: 1 }).await;
    assert_eq!(state_of(pool, &goal_id).await, (RunState::Paused, 2));
    work::command(pool, &goal_id, Command::Resume { revision: 2 }).await;
    assert_eq!(state_of(pool, &goal_id).await, (RunState::Running, 2));
    let claim = Command::Claim {
        run_id: "beside-the-live-one".to_owned(),
        harness_id: String::new(),
        account_id: String::new(),
    };
    assert_eq!(refused(pool, &goal_id, claim).await, Refusal::Stale);
    assert!(live(pool, &goal_id).await);
}

#[tokio::test]
async fn a_dispatch_claimed_before_an_owner_hold_is_released_before_transmit() {
    let fixture = fixture().await;
    let pool = &fixture.pool;
    let admitted = admit(&fixture, "msg-1").await;
    let goal_id = admitted.goal_id.as_str();
    let r1 = admitted.dispatch_request_id.as_str();
    // Claimed, and the owner's hold lands before anything is typed.
    let attempt = work::claim(pool, goal_id).await;
    work::command(pool, goal_id, Command::Pause { revision: 1 }).await;
    assert_eq!(
        dispatch_state(pool, r1).await,
        "claimed",
        "the hold leaves a claim alone"
    );
    work::command(pool, goal_id, not_sent(&attempt)).await;
    assert_eq!(dispatch_state(pool, r1).await, "released");
    assert_eq!(state_of(pool, goal_id).await, (RunState::Paused, 2));
    assert_eq!(
        refused(pool, goal_id, not_sent(&attempt)).await,
        Refusal::InvalidPhase(Phase::Queued)
    );
    assert_eq!(
        refused(pool, goal_id, started_as(&attempt, "S1")).await,
        Refusal::InvalidPhase(Phase::Queued)
    );

    // A correction during the claim: the released send goes again with the corrected text.
    let goal_id = admit(&fixture, "msg-2").await.goal_id;
    let attempt = work::claim(pool, &goal_id).await;
    let correct = Command::Correct {
        revision: 1,
        text: "Corrected instruction.".to_owned(),
    };
    work::command(pool, &goal_id, correct).await;
    work::command(pool, &goal_id, not_sent(&attempt)).await;
    assert_eq!(state_of(pool, &goal_id).await, (RunState::Ready, 2));
    let fresh = work::claim(pool, &goal_id).await;
    let instruction: String =
        sqlx::query_scalar("SELECT instruction FROM supervisor_dispatches WHERE run_id = ?")
            .bind(&fresh.run_id)
            .fetch_one(pool)
            .await
            .unwrap();
    assert!(
        instruction.contains("Corrected instruction."),
        "{instruction}"
    );
}

#[tokio::test]
async fn scenario_a_a_dispatch_in_flight_blocks_every_path_to_a_second_send() {
    let fixture = fixture().await;
    let pool = &fixture.pool;
    let admitted = admit(&fixture, "msg-1").await;
    let goal_id = admitted.goal_id.as_str();
    let attempt = work::claim(pool, goal_id).await;
    let claim = || Command::Claim {
        run_id: "second".to_owned(),
        harness_id: String::new(),
        account_id: String::new(),
    };
    assert_eq!(refused(pool, goal_id, claim()).await, Refusal::Stale);
    let r2 = work::correct(pool, goal_id, 1, "Second instruction.").await;
    assert_eq!(refused(pool, goal_id, claim()).await, Refusal::Stale);
    assert!(ready_dispatches(pool, 10).await.unwrap().is_empty());
    let forced = sqlx::query(
        "UPDATE supervisor_dispatches SET state = 'claimed', claimed_at = 't' WHERE request_id = ?",
    )
    .bind(&r2)
    .execute(pool)
    .await;
    assert!(
        forced.is_err(),
        "the schema refuses a second dispatch in flight"
    );
    assert_eq!(dispatch_state(pool, &r2).await, "ready");

    work::command(pool, goal_id, started_as(&attempt, "S1")).await;
    assert!(live(pool, goal_id).await);
    assert_eq!(refused(pool, goal_id, claim()).await, Refusal::Stale);
}

/// Review scenario B: a claim left across a pause and resume stays the one in flight, and a
/// stale release never reopens a goal whose newer claim is in flight.
#[tokio::test]
async fn scenario_b_a_stale_release_never_reopens_a_goal_with_a_newer_claim() {
    let fixture = fixture().await;
    let pool = &fixture.pool;
    let goal_id = admit(&fixture, "msg-1").await.goal_id;
    let first = work::claim(pool, &goal_id).await;
    work::command(pool, &goal_id, Command::Pause { revision: 1 }).await;
    work::command(pool, &goal_id, Command::Resume { revision: 2 }).await;
    let claim = Command::Claim {
        run_id: "second".to_owned(),
        harness_id: String::new(),
        account_id: String::new(),
    };
    assert_eq!(refused(pool, &goal_id, claim).await, Refusal::Stale);
    work::command(pool, &goal_id, not_sent(&first)).await;
    work::claim(pool, &goal_id).await;
    assert_eq!(
        refused(pool, &goal_id, not_sent(&first)).await,
        Refusal::Stale
    );
    assert_eq!(state_of(pool, &goal_id).await.0, RunState::Dispatching);
}

/// Review scenario C: once the owner asked for a resend, the original send is fenced even when
/// the resend itself is released before transmission.
#[tokio::test]
async fn scenario_c_a_released_resend_does_not_revive_the_original() {
    let fixture = fixture().await;
    let pool = &fixture.pool;
    let goal_id = admit(&fixture, "msg-1").await.goal_id;
    let first = work::claim(pool, &goal_id).await;
    work::command(pool, &goal_id, unknown(&first)).await;
    resend(pool, &goal_id).await;
    let second = work::claim(pool, &goal_id).await;
    let revision = state_of(pool, &goal_id).await.1;
    work::command(
        pool,
        &goal_id,
        Command::Pause {
            revision: u64::try_from(revision).unwrap(),
        },
    )
    .await;
    work::command(pool, &goal_id, not_sent(&second)).await;
    assert_eq!(
        refused(pool, &goal_id, started_as(&first, "S1")).await,
        Refusal::InvalidPhase(Phase::Queued)
    );
    assert!(!live(pool, &goal_id).await);
}

#[tokio::test]
async fn an_unconfirmed_claim_is_uncertain_until_the_owner_answers() {
    let fixture = fixture().await;
    let pool = &fixture.pool;
    let admitted = admit(&fixture, "msg-1").await;
    let goal_id = admitted.goal_id.as_str();
    let r1 = admitted.dispatch_request_id.as_str();
    let attempt = work::claim(pool, goal_id).await;
    // What recovery records for a claim with no proof that nothing was typed.
    work::command(pool, goal_id, unknown(&attempt)).await;
    assert_eq!(
        state_of(pool, goal_id).await,
        (RunState::DeliveryUncertain, 1)
    );
    let claim = Command::Claim {
        run_id: "second".to_owned(),
        harness_id: String::new(),
        account_id: String::new(),
    };
    assert_eq!(refused(pool, goal_id, claim).await, Refusal::Stale);
    assert_eq!(
        refused(pool, goal_id, unknown(&attempt)).await,
        Refusal::Stale
    );

    resend(pool, goal_id).await;
    assert_eq!(state_of(pool, goal_id).await.0, RunState::Ready);
    assert_ne!(
        dispatch_state(pool, r1).await,
        "claimed",
        "its row is kept, not live"
    );
    let again = work::claim(pool, goal_id).await;
    assert_ne!(again.request, attempt.request);
}

/// Exploration bounds: claims per goal and steps per ordering.
const WALK_ATTEMPTS: usize = 3;
const WALK_DEPTH: usize = 7;

/// One event of the delivery protocol. Indexes name a goal's attempts in claim order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Step {
    Claim,
    /// Proof that nothing was typed: only for an attempt nothing was typed for.
    NotSent(usize),
    Started(usize),
    Settled(usize),
    Unknown(usize),
    Pause,
    Resume,
    Resend,
}

/// Replays `path` on a fresh goal, checks the send rules after every step, cancels the goal and
/// returns what later steps can depend on, with the steps that may follow.
async fn walk(fixture: &Fixture, walk_id: usize, path: &[Step]) -> (String, Vec<Step>) {
    let pool = &fixture.pool;
    let goal_id = admit(fixture, &format!("walk-{walk_id}")).await.goal_id;
    let mut attempts: Vec<Attempt> = Vec::new();
    // Attempts whose bytes may have left.
    let mut typed = BTreeSet::new();
    let mut outcomes = String::new();
    for step in path {
        let work = work::load(pool, &goal_id).await;
        let revision = work.revision;
        let (command, about) = match *step {
            Step::Claim => (
                Command::Claim {
                    run_id: format!("walk-{walk_id}-{}", attempts.len()),
                    harness_id: String::new(),
                    account_id: String::new(),
                },
                None,
            ),
            Step::NotSent(i) => (not_sent(&attempts[i]), Some(i)),
            Step::Started(i) => (started_as(&attempts[i], "S1"), Some(i)),
            Step::Settled(i) => (ended(&attempts[i]), Some(i)),
            Step::Unknown(i) => (unknown(&attempts[i]), Some(i)),
            Step::Pause => (Command::Pause { revision }, None),
            Step::Resume => (Command::Resume { revision }, None),
            Step::Resend => (
                Command::ResolveSend {
                    revision,
                    resolution: SendResolution::Resend,
                },
                None,
            ),
        };
        let accepted = match work::try_command(pool, &goal_id, command).await {
            Ok(_) => true,
            Err(StoreError::Refused(_)) => false,
            Err(error) => panic!("{path:?}: {error}"),
        };
        outcomes.push(if accepted { '+' } else { '-' });
        if accepted {
            if let (Step::Started(i) | Step::Unknown(i) | Step::Settled(i), _) = (*step, about) {
                typed.insert(i);
            }
            if *step == Step::Claim {
                let claimed = work::attempt(pool, &goal_id).await;
                assert!(
                    typed
                        .iter()
                        .all(|i| attempts[*i].request != claimed.request),
                    "{path:?}: a typed request was claimed again"
                );
                attempts.push(claimed);
            }
        }
        let rows = dispatch_rows(pool, &goal_id).await;
        let live = rows
            .iter()
            .filter(|row| row.1 == "claimed" || row.1 == "started")
            .count();
        assert!(live <= 1, "{path:?}: two attempts in flight: {rows:?}");
    }
    let work = work::load(pool, &goal_id).await;
    let rows = dispatch_rows(pool, &goal_id).await;
    let fingerprint = format!(
        "{:?}|{:?}|{:?}|{typed:?}|{}",
        work.phase,
        work.blocks
            .iter()
            .map(|block| block.kind)
            .collect::<Vec<_>>(),
        rows.iter().map(|row| row.1.as_str()).collect::<Vec<_>>(),
        attempts.len()
    );
    let mut next = vec![Step::Pause, Step::Resume, Step::Resend];
    if attempts.len() < WALK_ATTEMPTS {
        next.push(Step::Claim);
    }
    for i in 0..attempts.len() {
        next.extend([Step::Started(i), Step::Settled(i), Step::Unknown(i)]);
        if !typed.contains(&i) {
            next.push(Step::NotSent(i));
        }
    }
    let cancel = Command::Cancel {
        revision: work.revision,
        cause: ferryx_hub_work::CancelCause::Owner,
        cancelled_with: Vec::new(),
    };
    work::command(pool, &goal_id, cancel).await;
    (fingerprint, next)
}

/// Every ordering of claim, not sent, started, settled, unknown, pause, resume and resend, up to
/// [`WALK_DEPTH`] steps, explored breadth-first with orderings that reach an already seen state
/// pruned. Deterministic.
#[tokio::test]
async fn every_bounded_event_ordering_keeps_at_most_one_dispatch_in_flight() {
    let fixture = fixture().await;
    let mut walks = 0;
    let (root, candidates) = walk(&fixture, walks, &[]).await;
    let mut seen = HashSet::from([root]);
    let mut frontier = vec![(Vec::<Step>::new(), candidates)];
    for _ in 0..WALK_DEPTH {
        let mut next = Vec::new();
        for (path, candidates) in &frontier {
            for step in candidates {
                walks += 1;
                let mut child = path.clone();
                child.push(*step);
                let (state, following) = walk(&fixture, walks, &child).await;
                if seen.insert(state) {
                    next.push((child, following));
                }
            }
        }
        frontier = next;
    }
    assert!(seen.len() > 20, "explored only {} states", seen.len());
}

/// Primary key of every row of a table rebuilt by migration 0074, with its rowid.
async fn rebuilt_ids(pool: &SqlitePool, table: &str, key: &str) -> Vec<(i64, String)> {
    sqlx::query_as(&format!(
        "SELECT rowid, CAST({key} AS TEXT) FROM {table} ORDER BY rowid"
    ))
    .fetch_all(pool)
    .await
    .unwrap()
}

async fn sequences(pool: &SqlitePool) -> Vec<(String, i64)> {
    sqlx::query_as("SELECT name, seq FROM sqlite_sequence ORDER BY name")
        .fetch_all(pool)
        .await
        .unwrap()
}

/// The counters of `before` as they are now; a later migration may add counters of its own.
async fn sequences_of(pool: &SqlitePool, before: &[(String, i64)]) -> Vec<(String, i64)> {
    let mut now = sequences(pool).await;
    now.retain(|(name, _)| before.iter().any(|(kept, _)| kept == name));
    now
}

async fn accepted(pool: &SqlitePool, sql: &str) -> bool {
    sqlx::query(sql).execute(pool).await.is_ok()
}

const REBUILT_0074: &[(&str, &str)] = &[
    ("inbox_items", "id"),
    ("supervisor_channel_bindings", "binding_id"),
    ("supervisor_requests", "id"),
    ("supervisor_memory_sources", "source_id"),
    ("supervisor_questions", "question_id"),
];

const SHA: &str = "0000000000000000000000000000000000000000000000000000000000000000";

async fn pre_telegram_hub() -> Fixture {
    filled_hub(PRE_TELEGRAM_SCHEMA_VERSION).await
}

/// A hub at `version` with one row in every table 0074 and 0948 rebuild, one inbox decision on
/// the inbox item, and one admitted request bound to the channel binding.
async fn filled_hub(version: i64) -> Fixture {
    let pool = bare_memory_pool().await;
    Migrator::new(SchemaUpTo(version))
        .await
        .unwrap()
        .run(&pool)
        .await
        .unwrap();
    ferryx_hub::lanes::kibitzer::ensure_schema(&pool)
        .await
        .unwrap();
    let fixture = fixture_on(pool).await;
    let supervisor_id = &fixture.identity.supervisor_id;
    let binding_id = "11111111-1111-1111-1111-111111111111";
    let rows = [
        "INSERT INTO inbox_items(id, source, source_ref, snippet, received_at, raw_hash,
                collected_at)
         VALUES('kakao:1', 'kakao', 'room-1:log-1', 'hello', '2026-12-01T00:00:00Z', 'h1',
                '2026-12-01T00:00:00Z')"
            .to_owned(),
        "INSERT INTO inbox_decisions(item_id, class, reason, status, decided_at)
         VALUES('kakao:1', 'owner', 'asks the owner', 'open', '2026-12-01T00:00:00Z')"
            .to_owned(),
        format!(
            "INSERT INTO supervisor_channel_bindings(binding_id, supervisor_id, provider,
                    channel_id, owner_principal, created_at, updated_at)
             VALUES('{binding_id}', '{supervisor_id}', 'slack', 'C1', '{OWNER}',
                    '2026-12-01T00:00:00Z', '2026-12-01T00:00:00Z')"
        ),
        format!(
            "INSERT INTO supervisor_memory_sources(source_id, supervisor_id, owner_principal,
                    source_adapter, source_message_id, action, body, body_sha256, state,
                    created_at, updated_at)
             VALUES('mem-1', '{supervisor_id}', '{OWNER}', 'import', 'turn-1', 'ingest', 'note',
                    '{SHA}', 'pending', '2026-12-01T00:00:00Z', '2026-12-01T00:00:00Z')"
        ),
        format!(
            "INSERT INTO supervisor_questions(question_id, supervisor_id, owner_principal,
                    adapter, conversation_id, missing, options_json, draft_json, created_at)
             VALUES('22222222-2222-2222-2222-222222222222', '{supervisor_id}', '{OWNER}',
                    'slack', 'C1', 'project', '[]', '{{}}', '2026-12-01T00:00:00Z')"
        ),
        "INSERT INTO cron_runs(id, job_id, status, started_at)
         VALUES('run-1', 'job-1', 'done', '2026-12-01T00:00:00Z')"
            .to_owned(),
    ];
    for sql in rows {
        sqlx::query(&sql).execute(&fixture.pool).await.unwrap();
    }
    let mut bound = request(&fixture, "bound-1", BODY);
    bound.channel_binding_id = Some(binding_id.into());
    admit_across_schemas(&fixture.pool, &bound).await;
    // A counter above the highest id: a copy-rebuild would lower it to the max id.
    sqlx::query("UPDATE sqlite_sequence SET seq = 41 WHERE name = 'supervisor_requests'")
        .execute(&fixture.pool)
        .await
        .unwrap();
    fixture
}

#[tokio::test]
async fn telegram_and_system_adapters_widen_keeping_every_row_id_and_sequence() {
    let fixture = pre_telegram_hub().await;
    let pool = &fixture.pool;
    let supervisor_id = fixture.identity.supervisor_id.clone();
    let mut ids_before = BTreeMap::new();
    for (table, key) in REBUILT_0074 {
        let ids = rebuilt_ids(pool, table, key).await;
        assert_eq!(ids.len(), 1, "{table} is seeded with one row");
        ids_before.insert(*table, ids);
    }
    let counts_before = row_counts(pool).await;
    let sequences_before = sequences(pool).await;
    assert!(sequences_before.contains(&("supervisor_requests".to_owned(), 41)));
    assert!(
        !accepted(
            pool,
            "INSERT INTO inbox_items(id, source, source_ref, snippet, received_at, raw_hash,
                    collected_at)
             VALUES('tg:0', 'telegram', 'chat:0', 'x', 'now', 'h', 'now')"
        )
        .await,
        "0073 refuses telegram"
    );

    ferryx_hub::storage::migrate(pool).await.unwrap();

    for (table, key) in REBUILT_0074 {
        assert_eq!(
            rebuilt_ids(pool, table, key).await,
            ids_before[table],
            "{table} kept its rows and ids"
        );
    }
    let counts_after = row_counts(pool).await;
    for (table, rows) in &counts_before {
        if is_gone(table) {
            continue;
        }
        assert_eq!(
            counts_after.get(table),
            Some(rows),
            "{table} lost or gained rows"
        );
    }
    assert_eq!(counts_after.get("kakao_room_reads"), Some(&0));
    assert_eq!(
        sequences_of(pool, &sequences_before).await,
        sequences_before
    );
    let violations: Vec<(String,)> =
        sqlx::query_as("SELECT \"table\" FROM pragma_foreign_key_check")
            .fetch_all(pool)
            .await
            .unwrap();
    assert!(violations.is_empty(), "{violations:?}");
    assert_eq!(
        count(
            pool,
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'trigger'
               AND name = 'kibitzer_inbox_insert' AND tbl_name = 'inbox_items'"
        )
        .await,
        1
    );
    let indexes: Vec<String> = sqlx::query_scalar(
        "SELECT name FROM sqlite_master WHERE type = 'index' AND sql IS NOT NULL
           AND tbl_name IN ('supervisor_requests','supervisor_memory_sources',
                            'supervisor_questions')
         ORDER BY name",
    )
    .fetch_all(pool)
    .await
    .unwrap();
    assert_eq!(
        indexes,
        [
            "idx_supervisor_memory_sources_ingest_state",
            "idx_supervisor_memory_sources_receipt",
            "idx_supervisor_questions_asked_by",
            "idx_supervisor_questions_open",
            "idx_supervisor_questions_open_status",
            "idx_supervisor_requests_goal",
            "idx_supervisor_requests_msg_id",
            "uq_supervisor_requests_one_adoption",
        ]
    );

    let goal_id: String = sqlx::query_scalar("SELECT goal_id FROM supervisor_requests")
        .fetch_one(pool)
        .await
        .unwrap();
    let binding = |n: u8, provider: &str| {
        format!(
            "INSERT INTO supervisor_channel_bindings(binding_id, supervisor_id, provider,
                    channel_id, owner_principal, created_at, updated_at)
             VALUES('3333333{n}-3333-3333-3333-333333333333', '{supervisor_id}', '{provider}',
                    'chat-{n}', '{OWNER}', 'now', 'now')"
        )
    };
    let request_row = |adapter: &str| {
        format!(
            "INSERT INTO supervisor_requests(source_adapter, source_message_id, body,
                    body_sha256, supervisor_id, goal_id, owner_principal, admitted_revision,
                    created_at)
             VALUES('{adapter}', '{adapter}-1', 'b', '{SHA}', '{supervisor_id}', '{goal_id}',
                    '{OWNER}', 1, 'now')"
        )
    };
    let memory = |adapter: &str| {
        format!(
            "INSERT INTO supervisor_memory_sources(source_id, supervisor_id, owner_principal,
                    source_adapter, source_message_id, action, body, body_sha256, state,
                    created_at, updated_at)
             VALUES('mem-{adapter}', '{supervisor_id}', '{OWNER}', '{adapter}', 'm', 'ingest',
                    'b', '{SHA}', 'pending', 'now', 'now')"
        )
    };
    let question = |n: u8, adapter: &str| {
        format!(
            "INSERT INTO supervisor_questions(question_id, supervisor_id, owner_principal,
                    adapter, conversation_id, missing, options_json, draft_json, created_at)
             VALUES('4444444{n}-4444-4444-4444-444444444444', '{supervisor_id}', '{OWNER}',
                    '{adapter}', 'chat', 'host', '[]', '{{}}', 'now')"
        )
    };
    let inbox = |source: &str| {
        format!(
            "INSERT INTO inbox_items(id, source, source_ref, snippet, received_at, raw_hash,
                    collected_at, room_type)
             VALUES('{source}:1', '{source}', 'chat:1', 'x', 'now', 'h', 'now', 'DirectChat')"
        )
    };
    assert!(accepted(pool, &binding(1, "telegram")).await);
    assert!(!accepted(pool, &binding(2, "system")).await);
    assert!(accepted(pool, &request_row("telegram")).await);
    assert!(accepted(pool, &request_row("system")).await);
    assert!(!accepted(pool, &request_row("import")).await);
    assert!(accepted(pool, &memory("telegram")).await);
    assert!(accepted(pool, &memory("system")).await);
    assert!(accepted(pool, &question(1, "telegram")).await);
    assert!(!accepted(pool, &question(2, "system")).await);
    assert!(accepted(pool, &inbox("telegram")).await);
    assert!(!accepted(pool, &inbox("system")).await);
    assert!(
        accepted(
            pool,
            "INSERT INTO kakao_room_reads(room_id, last_read_log_id, unread_count, updated_at)
             VALUES('room-1', 'log-1', 0, 'now')"
        )
        .await
    );
    assert!(
        accepted(
            pool,
            "UPDATE cron_runs SET started_by = 'verifier:goal-1' WHERE id = 'run-1'"
        )
        .await
    );
    assert_eq!(
        "telegram".parse::<ChannelProvider>().unwrap(),
        ferryx_hub::chat::telegram::PROVIDER
    );
    assert_eq!(
        "system".parse::<ChannelProvider>().unwrap(),
        ChannelProvider::SYSTEM
    );
}

#[tokio::test]
async fn a_row_the_widened_checks_still_refuse_fails_0074_without_losing_it() {
    let fixture = pre_telegram_hub().await;
    let pool = &fixture.pool;
    sqlx::query("PRAGMA ignore_check_constraints = ON")
        .execute(pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO inbox_items(id, source, source_ref, snippet, received_at, raw_hash,
                collected_at)
         VALUES('bogus:1', 'bogus', 'x', 'x', 'now', 'h', 'now')",
    )
    .execute(pool)
    .await
    .unwrap();
    sqlx::query("PRAGMA ignore_check_constraints = OFF")
        .execute(pool)
        .await
        .unwrap();
    let before = row_counts(pool).await;

    assert!(ferryx_hub::storage::migrate(pool).await.is_err());

    assert_eq!(
        row_counts(pool).await,
        before,
        "a failed 0074 changes nothing"
    );
    assert_eq!(
        count(
            pool,
            "SELECT COUNT(*) FROM _sqlx_migrations WHERE version > 73"
        )
        .await,
        0
    );
}

/// Every table, index and trigger of the rebuilt tables, as its name and owning table.
async fn schema_objects(pool: &SqlitePool) -> Vec<(String, String)> {
    sqlx::query_as(
        "SELECT name, tbl_name FROM sqlite_master WHERE type IN ('table', 'index', 'trigger')
         ORDER BY name",
    )
    .fetch_all(pool)
    .await
    .unwrap()
}

#[tokio::test]
async fn open_harness_kinds_keep_the_saved_agents_and_take_a_new_one() {
    let pool = bare_memory_pool().await;
    Migrator::new(SchemaUpTo(948))
        .await
        .unwrap()
        .run(&pool)
        .await
        .unwrap();
    let insert = "INSERT INTO supervisor_harnesses
        (id, name, kind, command, args_json, default_model, permission_mode, enabled, created_at, updated_at)
        VALUES (?1, 'Mine', ?2, 'claude', '[\"-p\"]', 'm1', 'plan', 0, 't1', 't2')";
    let saved =
        "SELECT id, name, kind, command, args_json, default_model, permission_mode, enabled,
        created_at, updated_at FROM supervisor_harnesses WHERE id = 'mine'";
    type Saved = (
        String,
        String,
        String,
        String,
        String,
        String,
        String,
        i64,
        String,
        String,
    );
    sqlx::query(insert)
        .bind("mine")
        .bind("claude_code")
        .execute(&pool)
        .await
        .unwrap();
    let before: Saved = sqlx::query_as(saved).fetch_one(&pool).await.unwrap();

    ferryx_hub::storage::migrate(&pool).await.unwrap();

    let after: Saved = sqlx::query_as(saved).fetch_one(&pool).await.unwrap();
    assert_eq!(after, before);
    sqlx::query(insert)
        .bind("new")
        .bind("omp")
        .execute(&pool)
        .await
        .unwrap();
}

#[tokio::test]
async fn app_chats_move_to_the_core_and_keep_what_the_owner_wired_elsewhere() {
    let pool = bare_memory_pool().await;
    Migrator::new(SchemaUpTo(949))
        .await
        .unwrap()
        .run(&pool)
        .await
        .unwrap();
    let rows = [
        "INSERT INTO supervisor_harnesses(id, name, kind, command, created_at, updated_at)
         VALUES('mhc', 'Mine', 'codex', 'codex', 't1', 't1'),
               ('script', 'Script', 'custom', 'sh', 't1', 't1')",
        "INSERT INTO supervisor_chat_threads(thread_id, parent_thread_id, title, host_id,
                harness_id, model_override, created_at, updated_at)
         VALUES('app', NULL, 'App', 'h', 'mhc', 'gpt-6', 't1', 't1'),
               ('child', 'app', 'Child', 'h', 'mhc', 'gpt-6', 't1', 't1'),
               ('own', NULL, 'Own', 'h', 'script', NULL, 't1', 't1'),
               ('hooked', NULL, 'Hooked', 'h', 'mhc', 'gpt-6', 't1', 't1')",
        "INSERT INTO inbound_webhooks(id, name, secret_ciphertext, provider, target_kind,
                target_id, created_at)
         VALUES('hook', 'Hook', x'00', 'generic', 'supervisor_thread', 'hooked', 't1')",
    ];
    for row in rows {
        sqlx::query(row).execute(&pool).await.unwrap();
    }

    ferryx_hub::storage::migrate(&pool).await.unwrap();

    let threads: Vec<(String, String, Option<String>)> = sqlx::query_as(
        "SELECT thread_id, harness_id, model_override FROM supervisor_chat_threads
         ORDER BY thread_id",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    let row = |id: &str, harness: &str, model: Option<&str>| {
        (id.to_owned(), harness.to_owned(), model.map(str::to_owned))
    };
    assert_eq!(
        threads,
        [
            row("app", "supervisor-core", None),
            row("child", "mhc", Some("gpt-6")),
            row("hooked", "mhc", Some("gpt-6")),
            row("own", "script", None),
        ]
    );
    let core = ferryx_hub::harness::core_harness(&pool).await.unwrap();
    assert!(core.enabled && core.id == "supervisor-core");
}

#[tokio::test]
async fn open_channel_providers_keep_every_row_and_need_no_list_for_a_new_messenger() {
    let fixture = filled_hub(947).await;
    let pool = &fixture.pool;
    let supervisor_id = fixture.identity.supervisor_id.clone();
    let mut ids_before = BTreeMap::new();
    for (table, key) in REBUILT_0074 {
        ids_before.insert(*table, rebuilt_ids(pool, table, key).await);
    }
    let counts_before = row_counts(pool).await;
    let sequences_before = sequences(pool).await;
    let objects_before = schema_objects(pool).await;

    Migrator::new(SchemaUpTo(948))
        .await
        .unwrap()
        .run(pool)
        .await
        .unwrap();

    for (table, key) in REBUILT_0074 {
        assert_eq!(
            rebuilt_ids(pool, table, key).await,
            ids_before[table],
            "{table}"
        );
    }
    let counts_after = row_counts(pool).await;
    for (table, rows) in &counts_before {
        assert_eq!(counts_after.get(table), Some(rows), "{table}");
    }
    assert_eq!(
        sequences_of(pool, &sequences_before).await,
        sequences_before
    );
    let objects_after = schema_objects(pool).await;
    for object in &objects_before {
        assert!(objects_after.contains(object), "{object:?} is gone");
    }
    let violations: Vec<(String,)> =
        sqlx::query_as("SELECT \"table\" FROM pragma_foreign_key_check")
            .fetch_all(pool)
            .await
            .unwrap();
    assert!(violations.is_empty(), "{violations:?}");

    let binding = |n: u8, provider: &str| {
        format!(
            "INSERT INTO supervisor_channel_bindings(binding_id, supervisor_id, provider,
                    channel_id, owner_principal, created_at, updated_at)
             VALUES('3333333{n}-3333-3333-3333-333333333333', '{supervisor_id}', '{provider}',
                    'room-{n}', '{OWNER}', 'now', 'now')"
        )
    };
    assert!(accepted(pool, &binding(1, "matrix")).await);
    assert!(!accepted(pool, &binding(2, "system")).await);
    assert!(!accepted(pool, &binding(3, "")).await);
}

/// Migration 0083 gives every existing goal an empty completion judge streak, and writing the
/// streak columns logs no state event: the 0023 trigger fires only on run_state and revision,
/// so a judge failure never wakes the goal it backs off.
#[tokio::test]
async fn the_completion_judge_streak_upgrades_empty_and_its_writes_wake_nothing() {
    let pool = bare_memory_pool().await;
    Migrator::new(SchemaUpTo(82))
        .await
        .unwrap()
        .run(&pool)
        .await
        .unwrap();
    let fixture = fixture_on(pool).await;
    let receipt = admit(&fixture, "m-1").await;
    let pool = &fixture.pool;

    ferryx_hub::storage::migrate(pool).await.unwrap();

    let streak_sql = "SELECT verify_judge_failures, verify_judge_retry_at_ms,
                             verify_judge_first_failed_at_ms, verify_judge_alerted_at_ms
                        FROM supervisor_goals WHERE goal_id = ?";
    let streak: (i64, Option<i64>, Option<i64>, Option<i64>) = sqlx::query_as(streak_sql)
        .bind(&receipt.goal_id)
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(streak, (0, None, None, None));
    let events = count(pool, "SELECT COUNT(*) FROM supervisor_state_events").await;
    sqlx::query(
        "UPDATE supervisor_goals
            SET verify_judge_failures = 3, verify_judge_retry_at_ms = 1,
                verify_judge_first_failed_at_ms = 1, verify_judge_alerted_at_ms = 1
          WHERE goal_id = ?",
    )
    .bind(&receipt.goal_id)
    .execute(pool)
    .await
    .unwrap();
    assert_eq!(
        count(pool, "SELECT COUNT(*) FROM supervisor_state_events").await,
        events,
        "a streak write is not a state event"
    );
}

/// The hub opens again a question an older build marked answered in a turn that was cut off before
/// its goal: that turn runs again and answers it. An answer whose message is settled, that a goal
/// of its platform followed or whose source is known stays given. The older hub may answer after
/// the schema was upgraded under it, and the pass may run any number of times.
#[tokio::test]
async fn only_an_older_builds_answer_cut_off_before_its_goal_is_open_again() {
    let fixture = fixture().await;
    let pool = &fixture.pool;
    // The goal of the first answer; the others came after it.
    let mut goal = request(&fixture, "goal-of-c1", BODY);
    goal.source_adapter = ferryx_hub::chat::telegram::PROVIDER;
    let runtime = ferryx_hub::supervisor::SupervisorRuntime::of_test_thread();
    admit_request(pool, &runtime, &goal).await.unwrap();
    let now = Utc::now();
    let before = now - chrono::Duration::hours(1);
    let after = now + chrono::Duration::minutes(1);
    let rows = [
        ("C1", before, "running", None, None),
        ("C2", after, "answered", Some(after.to_rfc3339()), None),
        ("C3", after, "running", None, None),
        ("C4", after, "running", None, Some("telegram:C4:5")),
    ];
    for (channel, answered_at, turn_status, settled_at, answered_by) in rows {
        sqlx::query(
            "INSERT INTO supervisor_questions(question_id, supervisor_id, owner_principal,
                    adapter, conversation_id, channel_id, missing, options_json, draft_json,
                    status, created_at, answered_at, answered_by)
             VALUES(?, ?, ?, 'telegram', ?, ?, 'project', '[]', '{}', 'answered', ?, ?, ?)",
        )
        .bind(uuid::Uuid::new_v4().to_string())
        .bind(&fixture.identity.supervisor_id)
        .bind(OWNER)
        .bind(channel)
        .bind(channel)
        .bind((before - chrono::Duration::minutes(2)).to_rfc3339())
        .bind(answered_at.to_rfc3339())
        .bind(answered_by)
        .execute(pool)
        .await
        .unwrap();
        let admitted_at = (before - chrono::Duration::minutes(1)).to_rfc3339();
        sqlx::query(
            "INSERT INTO owner_answer_obligations(adapter, conversation_id, source_message_id,
                    channel_id, turn_status, admitted_at, answered_at, resume_json, retry_at)
             VALUES('telegram', ?, ?, ?, ?, ?, ?, '{}', ?)",
        )
        .bind(channel)
        .bind(format!("{channel}:5"))
        .bind(channel)
        .bind(turn_status)
        .bind(&admitted_at)
        .bind(settled_at)
        .bind(&admitted_at)
        .execute(pool)
        .await
        .unwrap();
    }

    // Work the owner started on another platform since says nothing about these answers.
    admit(&fixture, "later-on-slack").await;
    sqlx::query("UPDATE supervisor_requests SET created_at = ? WHERE source_adapter = 'slack'")
        .bind((after + chrono::Duration::minutes(1)).to_rfc3339())
        .execute(pool)
        .await
        .unwrap();

    assert_eq!(questions::reopen_unsourced(pool).await.unwrap(), 1);
    assert_eq!(questions::reopen_unsourced(pool).await.unwrap(), 0);

    let questions: Vec<(String, String, bool)> = sqlx::query_as(
        "SELECT channel_id, status, answered_at IS NULL FROM supervisor_questions
          ORDER BY channel_id",
    )
    .fetch_all(pool)
    .await
    .unwrap();
    assert_eq!(
        questions,
        [
            ("C1".to_owned(), "answered".to_owned(), false),
            ("C2".to_owned(), "answered".to_owned(), false),
            ("C3".to_owned(), "open".to_owned(), true),
            ("C4".to_owned(), "answered".to_owned(), false),
        ]
    );
}

/// Full-replay SQLite Migration Invariant Guard: applies every hub migration (`0001..0951+`) and
/// every memory-store migration (`0001..0002+`) in-memory and asserts that critical unique/partial
/// indexes, FTS5 virtual tables, required columns, tables, and foreign-key integrity survive.
#[tokio::test]
async fn all_migrations_preserve_critical_invariants() {
    let hub_pool = ferryx_hub::storage::memory().await.unwrap();
    let memory_store = ferryx_hub::sync::MemoryStore::in_memory().await.unwrap();

    let indexes: HashSet<String> =
        sqlx::query_scalar::<_, String>("SELECT name FROM sqlite_master WHERE type = 'index'")
            .fetch_all(&hub_pool)
            .await
            .unwrap()
            .into_iter()
            .collect();

    for required_index in [
        "idx_supervisor_chat_turns_request",
        "idx_supervisor_chat_turns_running_harness",
        "uq_supervisor_dispatches_one_ready",
        "uq_supervisor_dispatches_one_in_flight",
        "inbound_webhooks_target",
        "webhook_deliveries_received_at",
        "webhook_deliveries_hook_received",
        "idx_supervisor_mcp_servers_enabled",
    ] {
        assert!(
            indexes.contains(required_index),
            "critical SQLite index `{required_index}` missing after full migration replay"
        );
    }

    let tables: HashSet<String> =
        sqlx::query_scalar::<_, String>("SELECT name FROM sqlite_master WHERE type = 'table'")
            .fetch_all(&hub_pool)
            .await
            .unwrap()
            .into_iter()
            .collect();
    assert!(
        tables.contains("supervisor_mcp_servers"),
        "table `supervisor_mcp_servers` missing after full migration replay"
    );

    let cron_runs_cols: HashSet<String> =
        sqlx::query_scalar::<_, String>("SELECT name FROM pragma_table_info('cron_runs')")
            .fetch_all(&hub_pool)
            .await
            .unwrap()
            .into_iter()
            .collect();
    for col in ["delivered_at", "unstarted_occurrence"] {
        assert!(
            cron_runs_cols.contains(col),
            "column `cron_runs.{col}` missing after full migration replay"
        );
    }

    let chat_turns_cols: HashSet<String> = sqlx::query_scalar::<_, String>(
        "SELECT name FROM pragma_table_info('supervisor_chat_turns')",
    )
    .fetch_all(&hub_pool)
    .await
    .unwrap()
    .into_iter()
    .collect();
    for col in [
        "harness_id",
        "failure_note",
        "timeout_secs",
        "tool_calls_json",
    ] {
        assert!(
            chat_turns_cols.contains(col),
            "column `supervisor_chat_turns.{col}` missing after full migration replay"
        );
    }

    let fts_sql: Option<String> = sqlx::query_scalar(
        "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = 'synced_memories_fts'",
    )
    .fetch_optional(memory_store.pool())
    .await
    .unwrap();
    let fts_sql = fts_sql.expect("virtual table `synced_memories_fts` missing in MemoryStore");
    assert!(
        fts_sql.to_ascii_lowercase().contains("fts5"),
        "`synced_memories_fts` must be an FTS5 virtual table, got: {fts_sql}"
    );

    let hub_fk_violations: Vec<(String,)> =
        sqlx::query_as("SELECT \"table\" FROM pragma_foreign_key_check")
            .fetch_all(&hub_pool)
            .await
            .unwrap();
    assert!(
        hub_fk_violations.is_empty(),
        "hub PRAGMA foreign_key_check violations: {hub_fk_violations:?}"
    );

    let mem_fk_violations: Vec<(String,)> =
        sqlx::query_as("SELECT \"table\" FROM pragma_foreign_key_check")
            .fetch_all(memory_store.pool())
            .await
            .unwrap();
    assert!(
        mem_fk_violations.is_empty(),
        "memory store PRAGMA foreign_key_check violations: {mem_fk_violations:?}"
    );
}

/// A hub at the last schema with separate memory tables keeps every memory: ids, text, counters,
/// dates, and which work each lesson went into.
#[tokio::test]
async fn one_memory_store_keeps_every_row() {
    let pool = bare_memory_pool().await;
    Migrator::new(SchemaUpTo(944))
        .await
        .unwrap()
        .run(&pool)
        .await
        .unwrap();
    let sha = ferryx_hub::usage::sha256_hex("Prefers Bun");
    let owner = format!(
        "INSERT INTO supervisor_owner_memory(memory_id, kind, text, source, source_ref, project_id,
                keywords, injected, last_injected_at, created_at, seen_at)
         VALUES('{sha}', 'preference', 'Prefers Bun', 'owner', 'slack:C1/1', 'p-1',
                'bun prefers', 3, 't3', 't1', 't2')"
    );
    for sql in [
        owner.as_str(),
        "INSERT INTO supervisor_lessons(id, domain, project, rule, rationale, keywords,
                source_goal, evidence_ref, state, pinned, injected, helped, hurt,
                last_injected_at, created_at, updated_at)
         VALUES('l-1', 'goal', 'p-1', 'run verify.sh', 'it caught a bug', 'verify', 'g-0',
                'goal:g-1', 'effective', 1, 5, 4, 1, 't3', 't1', 't2')",
        "INSERT INTO lesson_injections(lesson_id, subject_ref, injected_at, outcome, settled_at)
         VALUES('l-1', 'goal:g-1', 't1', 'helped', 't2')",
        "INSERT INTO lesson_turn_injections(turn_ref, lesson_id, injected_at)
         VALUES('request-1', 'l-1', 't1')",
        "INSERT INTO memories(id, session_key, content, metadata_json, created_at, updated_at)
         VALUES('n-1', 'slack:C1:1', 'a scratch note', '{\"a\":1}', 't1', 't2')",
    ] {
        sqlx::query(sql).execute(&pool).await.unwrap();
    }

    ferryx_hub::storage::migrate(&pool).await.unwrap();

    type Row = (String, String, String, String, String, String, String);
    let rows: Vec<Row> = sqlx::query_as(
        "SELECT memory_id, kind, text, source_ref, metadata_json, created_at, updated_at
           FROM supervisor_memory ORDER BY kind",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    let row = |id: &str, kind: &str, text: &str, source: &str, metadata: &str| -> Row {
        let [id, kind, text, source, metadata, created, updated] =
            [id, kind, text, source, metadata, "t1", "t2"].map(str::to_owned);
        (id, kind, text, source, metadata, created, updated)
    };
    assert_eq!(
        rows,
        [
            row(
                "l-1",
                "lesson",
                "run verify.sh",
                "goal:g-1",
                r#"{"sourceGoal":"g-0"}"#
            ),
            row("n-1", "note", "a scratch note", "slack:C1:1", r#"{"a":1}"#),
            row(&sha, "preference", "Prefers Bun", "slack:C1/1", "{}"),
        ]
    );
    let lesson = ferryx_hub::supervisor::lessons::get(&pool, "l-1")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        (
            lesson.project.as_str(),
            lesson.pinned,
            lesson.injected,
            lesson.helped,
            lesson.hurt
        ),
        ("p-1", true, 5, 4, 1)
    );
    let injected: (i64, String, String) = sqlx::query_as(
        "SELECT injected, last_injected_at, project_id FROM supervisor_memory
          WHERE kind = 'preference'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(injected, (3, "t3".to_owned(), "p-1".to_owned()));
    let ledger: Vec<(String, Option<String>)> = sqlx::query_as(
        "SELECT subject_ref, outcome FROM supervisor_memory_injections ORDER BY subject_ref",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(
        ledger,
        [
            ("goal:g-1".to_owned(), Some("helped".to_owned())),
            ("turn:request-1".to_owned(), None),
        ]
    );
    let remaining = row_counts(&pool).await;
    for table in MERGED_INTO_ONE_MEMORY {
        assert!(!remaining.contains_key(table), "{table} is gone");
    }
}
