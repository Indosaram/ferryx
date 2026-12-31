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

fn started(run_id: &str, session: &str) -> Receipt {
    Receipt::Started {
        run_id: run_id.into(),
        provider_session_id: session.into(),
    }
}

fn settled(run_id: &str, session: &str) -> Receipt {
    Receipt::Settled {
        run_id: run_id.into(),
        provider_session_id: session.into(),
    }
}

async fn dispatch_state(pool: &SqlitePool, request_id: &str) -> String {
    sqlx::query_scalar("SELECT state FROM supervisor_dispatches WHERE request_id = ?")
        .bind(request_id)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn live(pool: &SqlitePool, goal_id: &str) -> bool {
    let mut conn = pool.acquire().await.unwrap();
    ferryx_hub::supervisor::has_live_run(&mut conn, goal_id)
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

/// Row count of every table except the migration ledger.
/// Tables 0951 moved into `supervisor_memory` and `supervisor_memory_injections`; the rows are
/// followed by `one_memory_store_keeps_every_row`.
const MERGED_INTO_ONE_MEMORY: [&str; 5] = [
    "lesson_injections",
    "lesson_turn_injections",
    "memories",
    "supervisor_lessons",
    "supervisor_owner_memory",
];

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
        if MERGED_INTO_ONE_MEMORY.contains(&table.as_str()) {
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
    let revised = revise_goal(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        goal_id,
        1,
    )
    .await
    .unwrap();
    assert_eq!(revised.revision, 2);
    assert_eq!(
        ready_intents(pool).await,
        0,
        "the revision-1 intent is superseded"
    );

    let stale = [
        transition_goal(
            pool,
            &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
            goal_id,
            1,
            RunState::Ready,
            RunState::Paused,
            None,
        )
        .await
        .map(|_| ()),
        revise_goal(
            pool,
            &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
            goal_id,
            1,
        )
        .await
        .map(|_| ()),
        enqueue_dispatch(
            pool,
            &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
            goal_id,
            1,
            "Use DONE",
        )
        .await
        .map(|_| ()),
        claim_dispatch(
            pool,
            &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
            &admitted.dispatch_request_id,
            1,
            1,
        )
        .await
        .map(|_| ()),
    ];
    for outcome in stale {
        let error = outcome.unwrap_err();
        assert_eq!(error.code(), "REVISION_CONFLICT", "{error}");
        assert!(matches!(
            error,
            SupervisorError::RevisionConflict {
                expected: 1,
                actual: 2,
                ..
            }
        ));
    }
    let goal = goal_of(pool, goal_id).await.unwrap().unwrap();
    assert_eq!((goal.run_state, goal.revision), (RunState::Ready, 2));
    assert_eq!(ready_intents(pool).await, 0);

    let old = claim_dispatch(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        &admitted.dispatch_request_id,
        2,
        1,
    )
    .await
    .unwrap_err();
    assert_eq!(old.code(), "NOT_CLAIMABLE", "{old}");
    let corrected = enqueue_dispatch(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        goal_id,
        2,
        "Use DONE instead of READY.",
    )
    .await
    .unwrap();
    assert_eq!((corrected.goal_revision, corrected.ordinal), (2, 1));
    assert!(matches!(
        enqueue_dispatch(
            pool,
            &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
            goal_id,
            2,
            "again"
        )
        .await,
        Err(SupervisorError::DispatchPending { .. })
    ));
    let claimed = claim_dispatch(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        &corrected.request_id,
        2,
        1,
    )
    .await
    .unwrap();
    assert_eq!(claimed.state, DispatchState::Claimed);
    assert_eq!(
        goal_of(pool, goal_id).await.unwrap().unwrap().run_state,
        RunState::Dispatching
    );
    let second = claim_dispatch(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        &corrected.request_id,
        2,
        1,
    )
    .await
    .unwrap_err();
    assert_eq!(second.code(), "NOT_CLAIMABLE", "a second claimer loses");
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
                revise_goal(
                    &pool,
                    &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
                    &goal_id,
                    1,
                )
                .await
            })
        })
        .collect();
    let mut outcomes = Vec::new();
    for writer in writers {
        outcomes.push(writer.await.unwrap());
    }
    let wins: Vec<i64> = outcomes
        .iter()
        .filter_map(|outcome| outcome.as_ref().ok().map(|goal| goal.revision))
        .collect();
    assert_eq!(wins, [2]);
    let conflicts: Vec<&str> = outcomes
        .iter()
        .filter_map(|outcome| outcome.as_ref().err().map(SupervisorError::code))
        .collect();
    assert_eq!(conflicts, ["REVISION_CONFLICT"]);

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
    assert!(matches!(
        transition_goal(
            pool,
            &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
            goal_id,
            1,
            RunState::Ready,
            RunState::Completed,
            None
        )
        .await,
        Err(SupervisorError::IllegalTransition {
            from: RunState::Ready,
            to: RunState::Completed,
            ..
        })
    ));
    assert!(matches!(
        transition_goal(
            pool,
            &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
            goal_id,
            1,
            RunState::Ready,
            RunState::Dispatching,
            None
        )
        .await,
        Err(SupervisorError::Invalid(_))
    ));
    let cancelled = transition_goal(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        goal_id,
        1,
        RunState::Ready,
        RunState::Cancelled,
        Some("owner cancelled"),
    )
    .await
    .unwrap();
    assert_eq!(cancelled.revision, 2, "an owner hold bumps the revision");
    assert_eq!(
        ready_intents(pool).await,
        0,
        "cancelling supersedes the unsent intent"
    );
    assert!(matches!(
        transition_goal(
            pool,
            &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
            goal_id,
            2,
            RunState::Cancelled,
            RunState::Ready,
            None
        )
        .await,
        Err(SupervisorError::IllegalTransition { .. })
    ));
    assert_eq!(
        revise_goal(
            pool,
            &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
            goal_id,
            2
        )
        .await
        .unwrap_err()
        .code(),
        "GOAL_CLOSED"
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
    assert!(satisfied.wake.is_none(), "a's other wait is still pending");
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
    assert!(replay.wake.is_none());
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
    assert!(progress.wake.is_none());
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
    let wake = failed.wake.expect("a failed dependency wakes its parent");
    assert_eq!(wake.cause, WakeCause::DependencyFailed);
    assert_eq!(
        (wake.goal_id.as_str(), wake.goal_revision, wake.generation),
        (a.as_str(), 1, 1)
    );
    assert_eq!(
        count(pool, "SELECT COUNT(*) FROM supervisor_wait_events").await,
        3
    );

    let due = Utc::now() + chrono::Duration::seconds(1);
    let pending = pending_wakes(pool, due, 10).await.unwrap();
    assert_eq!(pending, std::slice::from_ref(&wake));
    assert!(consume_wake(pool, wake.id).await.unwrap());
    assert!(
        !consume_wake(pool, wake.id).await.unwrap(),
        "a wake is consumed once"
    );
    assert!(pending_wakes(pool, due, 10).await.unwrap().is_empty());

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
}

#[tokio::test]
async fn dispatch_receipts_keep_accepted_started_settled_and_uncertain_apart() {
    let fixture = fixture().await;
    let pool = &fixture.pool;
    let admitted = admit(&fixture, "msg-1").await;
    let goal_id = admitted.goal_id.as_str();
    let request_id = admitted.dispatch_request_id.as_str();

    assert!(matches!(
        record_receipt(
            pool,
            &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
            request_id,
            1,
            &Receipt::Accepted
        )
        .await,
        Err(SupervisorError::ReceiptOutOfOrder {
            from: DispatchState::Ready,
            ..
        })
    ));
    claim_dispatch(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        request_id,
        1,
        1,
    )
    .await
    .unwrap();

    attach_session(pool, goal_id, 1, "pane-7").await.unwrap();
    attach_session(pool, goal_id, 1, "pane-7").await.unwrap();
    assert!(matches!(
        attach_session(pool, goal_id, 1, "pane-8").await,
        Err(SupervisorError::Invalid(_))
    ));
    let early_settle = settled("run-1", "pane-7");
    assert!(
        matches!(
            record_receipt(
                pool,
                &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
                request_id,
                1,
                &early_settle
            )
            .await,
            Err(SupervisorError::ReceiptOutOfOrder {
                from: DispatchState::Claimed,
                ..
            })
        ),
        "a claim that was never accepted or started cannot settle"
    );

    let accepted = record_receipt(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        request_id,
        1,
        &Receipt::Accepted,
    )
    .await
    .unwrap();
    assert_eq!(accepted.state, DispatchState::Accepted);
    assert!(accepted.accepted_at.is_some());
    assert_eq!(accepted.started_at, None, "acceptance is not a start");
    let repeated = record_receipt(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        request_id,
        1,
        &Receipt::Accepted,
    )
    .await
    .unwrap();
    assert_eq!(repeated, accepted);
    let other_session = record_receipt(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        request_id,
        1,
        &started("run-1", "pane-8"),
    )
    .await
    .unwrap_err();
    assert_eq!(other_session.code(), "SESSION_MISMATCH", "{other_session}");
    assert_eq!(
        transition_goal(
            pool,
            &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
            goal_id,
            1,
            RunState::Dispatching,
            RunState::Running,
            None
        )
        .await
        .unwrap_err()
        .code(),
        "NO_LIVE_RUN",
        "acceptance alone is not a running worker"
    );

    let start = record_receipt(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        request_id,
        1,
        &started("run-1", "pane-7"),
    )
    .await
    .unwrap();
    assert_eq!(start.state, DispatchState::Started);
    assert_eq!(start.run_id.as_deref(), Some("run-1"));
    assert_eq!(start.provider_session_id.as_deref(), Some("pane-7"));
    assert_eq!(start.accepted_at, accepted.accepted_at);
    let repeated_start = record_receipt(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        request_id,
        1,
        &started("run-1", "pane-7"),
    )
    .await
    .unwrap();
    assert_eq!(repeated_start, start);
    let binding = execution_binding_of(pool, goal_id).await.unwrap().unwrap();
    assert_eq!(binding.run_id.as_deref(), Some("run-1"));
    assert_eq!(binding.provider_session_id.as_deref(), Some("pane-7"));
    let running = transition_goal(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        goal_id,
        1,
        RunState::Dispatching,
        RunState::Running,
        None,
    )
    .await
    .unwrap();
    assert_eq!(
        (running.run_state, running.revision),
        (RunState::Running, 1)
    );
    let wrong_run = record_receipt(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        request_id,
        1,
        &settled("run-2", "pane-7"),
    )
    .await
    .unwrap_err();
    assert_eq!(wrong_run.code(), "RUN_MISMATCH", "{wrong_run}");

    let advanced = advance_generation(pool, goal_id, 1, Some("pane-9"))
        .await
        .unwrap();
    assert_eq!((advanced.generation, advanced.run_id), (2, None));
    for generation in [1, 2] {
        let stale = record_receipt(
            pool,
            &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
            request_id,
            generation,
            &early_settle,
        )
        .await
        .unwrap_err();
        assert_eq!(stale.code(), "STALE_GENERATION", "{stale}");
    }
    assert_eq!(
        advance_generation(pool, goal_id, 1, None)
            .await
            .unwrap_err()
            .code(),
        "STALE_GENERATION"
    );
    let states: Vec<String> =
        sqlx::query_scalar("SELECT state FROM supervisor_dispatches ORDER BY id")
            .fetch_all(pool)
            .await
            .unwrap();
    assert_eq!(states, ["started"], "stale receipts changed nothing");
}

#[tokio::test]
async fn an_owner_pause_fences_stale_run_state_writes_and_blocks_dispatch() {
    let fixture = fixture().await;
    let pool = &fixture.pool;
    let admitted = admit(&fixture, "msg-1").await;
    let goal_id = admitted.goal_id.as_str();
    let paused = transition_goal(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        goal_id,
        1,
        RunState::Ready,
        RunState::Paused,
        Some("owner paused"),
    )
    .await
    .unwrap();
    assert_eq!((paused.run_state, paused.revision), (RunState::Paused, 2));
    assert_eq!(
        ready_intents(pool).await,
        0,
        "the hold supersedes the intent decided before it"
    );

    // Decisions made before the pause, against revision 1.
    for (from, to) in [
        (RunState::Ready, RunState::AwaitingOwner),
        (RunState::Paused, RunState::Ready),
        (RunState::Dispatching, RunState::Running),
    ] {
        let error = transition_goal(
            pool,
            &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
            goal_id,
            1,
            from,
            to,
            None,
        )
        .await
        .unwrap_err();
        assert_eq!(error.code(), "REVISION_CONFLICT", "{from} -> {to}: {error}");
    }
    // The current revision but a stale state.
    let stale_state = transition_goal(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        goal_id,
        2,
        RunState::Ready,
        RunState::AwaitingOwner,
        None,
    )
    .await
    .unwrap_err();
    assert!(
        matches!(
            stale_state,
            SupervisorError::StateConflict {
                expected: RunState::Ready,
                actual: RunState::Paused,
                ..
            }
        ),
        "{stale_state}"
    );
    assert_eq!(stale_state.code(), "REVISION_CONFLICT");
    let stale_claim = claim_dispatch(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        &admitted.dispatch_request_id,
        1,
        1,
    )
    .await
    .unwrap_err();
    assert_eq!(stale_claim.code(), "REVISION_CONFLICT", "{stale_claim}");
    let superseded = claim_dispatch(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        &admitted.dispatch_request_id,
        2,
        1,
    )
    .await
    .unwrap_err();
    assert_eq!(superseded.code(), "NOT_CLAIMABLE", "{superseded}");
    let goal = goal_of(pool, goal_id).await.unwrap().unwrap();
    assert_eq!((goal.run_state, goal.revision), (RunState::Paused, 2));

    // No worker was ever started, so resuming cannot claim a running one.
    let no_run = transition_goal(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        goal_id,
        2,
        RunState::Paused,
        RunState::Running,
        None,
    )
    .await
    .unwrap_err();
    assert_eq!(no_run.code(), "NO_LIVE_RUN", "{no_run}");

    let resumed = transition_goal(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        goal_id,
        2,
        RunState::Paused,
        RunState::Ready,
        None,
    )
    .await
    .unwrap();
    assert_eq!((resumed.run_state, resumed.revision), (RunState::Ready, 2));
    assert!(
        ready_dispatches(pool, 10).await.unwrap().is_empty(),
        "the pre-pause intent stays superseded after resuming"
    );
    let fresh = enqueue_dispatch(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        goal_id,
        2,
        "Continue after the pause.",
    )
    .await
    .unwrap();
    assert_eq!(fresh.goal_revision, 2);
    let claimed = claim_dispatch(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        &fresh.request_id,
        2,
        1,
    )
    .await
    .unwrap();
    assert_eq!(claimed.state, DispatchState::Claimed);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_run_state_writes_at_one_revision_have_one_winner() {
    let (pool, dir) = file_pool().await;
    let fixture = fixture_on(pool).await;
    let goal_id = admit(&fixture, "msg-1").await.goal_id;

    // Two owner holds decided against revision 1 in state ready.
    let holds: Vec<_> = [RunState::Paused, RunState::AwaitingOwner]
        .into_iter()
        .map(|to| {
            let pool = fixture.pool.clone();
            let goal_id = goal_id.clone();
            tokio::spawn(async move {
                transition_goal(
                    &pool,
                    &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
                    &goal_id,
                    1,
                    RunState::Ready,
                    to,
                    None,
                )
                .await
            })
        })
        .collect();
    let mut outcomes = Vec::new();
    for hold in holds {
        outcomes.push(hold.await.unwrap());
    }
    let winners: Vec<RunState> = outcomes
        .iter()
        .filter_map(|outcome| outcome.as_ref().ok().map(|goal| goal.run_state))
        .collect();
    assert_eq!(winners.len(), 1);
    let conflicts: Vec<&str> = outcomes
        .iter()
        .filter_map(|outcome| outcome.as_ref().err().map(SupervisorError::code))
        .collect();
    assert_eq!(conflicts, ["REVISION_CONFLICT"]);
    let held = winners[0];
    let goal = goal_of(&fixture.pool, &goal_id).await.unwrap().unwrap();
    assert_eq!((goal.run_state, goal.revision), (held, 2));
    assert_eq!(ready_intents(&fixture.pool).await, 0);

    // Two moves that keep the revision, decided against the same state: the state is the fence.
    let moves: Vec<_> = [RunState::Ready, RunState::Degraded]
        .into_iter()
        .map(|to| {
            let pool = fixture.pool.clone();
            let goal_id = goal_id.clone();
            tokio::spawn(async move {
                transition_goal(
                    &pool,
                    &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
                    &goal_id,
                    2,
                    held,
                    to,
                    None,
                )
                .await
            })
        })
        .collect();
    let mut outcomes = Vec::new();
    for other in moves {
        outcomes.push(other.await.unwrap());
    }
    let winners: Vec<RunState> = outcomes
        .iter()
        .filter_map(|outcome| outcome.as_ref().ok().map(|goal| goal.run_state))
        .collect();
    assert_eq!(winners.len(), 1);
    let conflicts: Vec<&str> = outcomes
        .iter()
        .filter_map(|outcome| outcome.as_ref().err().map(SupervisorError::code))
        .collect();
    assert_eq!(conflicts, ["REVISION_CONFLICT"]);
    let goal = goal_of(&fixture.pool, &goal_id).await.unwrap().unwrap();
    assert_eq!((goal.run_state, goal.revision), (winners[0], 2));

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
    claim_dispatch(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        request_id,
        1,
        1,
    )
    .await
    .unwrap();
    attach_session(pool, goal_id, 1, "pane-7").await.unwrap();
    let uncertain = record_receipt(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        request_id,
        1,
        &Receipt::Uncertain {
            code: "SEND_TIMEOUT".into(),
        },
    )
    .await
    .unwrap();
    assert_eq!(uncertain.state, DispatchState::Uncertain);
    assert_eq!(uncertain.started_at, None);
    transition_goal(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        goal_id,
        1,
        RunState::Dispatching,
        RunState::DeliveryUncertain,
        Some("SEND_TIMEOUT"),
    )
    .await
    .unwrap();

    // A late receipt must name this dispatch's generation and the bound session.
    let wrong_session = record_receipt(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        request_id,
        1,
        &started("run-1", "pane-8"),
    )
    .await
    .unwrap_err();
    assert_eq!(wrong_session.code(), "SESSION_MISMATCH", "{wrong_session}");
    let wrong_generation = record_receipt(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        request_id,
        2,
        &started("run-1", "pane-7"),
    )
    .await
    .unwrap_err();
    assert_eq!(
        wrong_generation.code(),
        "STALE_GENERATION",
        "{wrong_generation}"
    );
    let not_yet = transition_goal(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        goal_id,
        1,
        RunState::DeliveryUncertain,
        RunState::Running,
        None,
    )
    .await
    .unwrap_err();
    assert_eq!(not_yet.code(), "NO_LIVE_RUN", "{not_yet}");

    let reconciled = record_receipt(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        request_id,
        1,
        &started("run-1", "pane-7"),
    )
    .await
    .unwrap();
    assert_eq!(reconciled.state, DispatchState::Started);
    assert_eq!(reconciled.run_id.as_deref(), Some("run-1"));
    assert_eq!(reconciled.provider_session_id.as_deref(), Some("pane-7"));
    assert!(reconciled.started_at.is_some());
    assert_eq!(reconciled.accepted_at, None, "no acceptance was ever seen");
    assert_eq!(reconciled.uncertain_code.as_deref(), Some("SEND_TIMEOUT"));
    assert_eq!(reconciled.uncertain_at, uncertain.uncertain_at);
    transition_goal(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        goal_id,
        1,
        RunState::DeliveryUncertain,
        RunState::Running,
        None,
    )
    .await
    .unwrap();
    let done = record_receipt(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        request_id,
        1,
        &settled("run-1", "pane-7"),
    )
    .await
    .unwrap();
    assert_eq!(done.state, DispatchState::Settled);
    assert_eq!(done.started_at, reconciled.started_at);
    let facts: (
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
    ) = sqlx::query_as(
        "SELECT accepted_at, started_at, settled_at, uncertain_at FROM supervisor_dispatches
         WHERE request_id = ?",
    )
    .bind(request_id)
    .fetch_one(pool)
    .await
    .unwrap();
    assert!(facts.0.is_none() && facts.1.is_some() && facts.2.is_some() && facts.3.is_some());

    // An uncertain dispatch whose start was never seen can still settle on its run.
    let other = admit(&fixture, "msg-2").await;
    claim_dispatch(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        &other.dispatch_request_id,
        1,
        1,
    )
    .await
    .unwrap();
    attach_session(pool, &other.goal_id, 1, "pane-8")
        .await
        .unwrap();
    record_receipt(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        &other.dispatch_request_id,
        1,
        &Receipt::Uncertain {
            code: "TURN_NOT_OBSERVED".into(),
        },
    )
    .await
    .unwrap();
    let direct = record_receipt(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        &other.dispatch_request_id,
        1,
        &settled("run-9", "pane-8"),
    )
    .await
    .unwrap();
    assert_eq!(direct.state, DispatchState::Settled);
    assert_eq!(direct.run_id.as_deref(), Some("run-9"));
    assert_eq!(
        direct.started_at, None,
        "a start that was never observed is not invented"
    );
    assert_eq!(direct.uncertain_code.as_deref(), Some("TURN_NOT_OBSERVED"));
    assert!(matches!(
        record_receipt(
            pool,
            &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
            &other.dispatch_request_id,
            1,
            &started("run-9", "pane-8")
        )
        .await,
        Err(SupervisorError::ReceiptOutOfOrder { .. })
    ));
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
    let admitted = admit_request(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        &AdmitRequest {
            owner_principal: LOCAL.into(),
            ..request(&fixture, "msg-1", BODY)
        },
    )
    .await
    .unwrap()
    .receipt;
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
    for sql in [
        "UPDATE lanes SET status = 'verified_done' WHERE key = ?",
        "UPDATE supervisor_goals SET run_state = 'completed' WHERE lane_key = ?",
        "UPDATE lanes SET status = 'working' WHERE key = ?",
    ] {
        sqlx::query(sql)
            .bind(&admitted.lane_key)
            .execute(pool)
            .await
            .unwrap();
    }
    let guarded = "UPDATE supervisor_goals SET updated_at = updated_at";
    assert!(
        sqlx::query(guarded).execute(pool).await.is_err(),
        "the lifecycle trigger refuses any update of the reopened goal"
    );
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
    assert!(
        sqlx::query(guarded).execute(pool).await.is_err(),
        "the lifecycle trigger is back"
    );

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
async fn a_late_reconcile_of_an_older_dispatch_leaves_the_newer_run_live() {
    let fixture = fixture().await;
    let pool = &fixture.pool;
    let admitted = admit(&fixture, "msg-1").await;
    let goal_id = admitted.goal_id.as_str();
    let r1 = admitted.dispatch_request_id.as_str();
    claim_dispatch(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        r1,
        1,
        1,
    )
    .await
    .unwrap();
    attach_session(pool, goal_id, 1, "S1").await.unwrap();
    record_receipt(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        r1,
        1,
        &Receipt::Uncertain {
            code: "SEND_TIMEOUT".into(),
        },
    )
    .await
    .unwrap();
    transition_goal(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        goal_id,
        1,
        RunState::Dispatching,
        RunState::DeliveryUncertain,
        Some("SEND_TIMEOUT"),
    )
    .await
    .unwrap();
    let unresolved = transition_goal(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        goal_id,
        1,
        RunState::DeliveryUncertain,
        RunState::Ready,
        None,
    )
    .await
    .unwrap_err();
    assert_eq!(unresolved.code(), "DISPATCH_IN_FLIGHT", "{unresolved}");
    resolve_uncertain_delivery(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        goal_id,
        1,
        RunState::DeliveryUncertain,
        Some("owner chose to resend"),
    )
    .await
    .unwrap();
    let r2 = enqueue_dispatch(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        goal_id,
        1,
        "Resend the instruction.",
    )
    .await
    .unwrap();
    assert_eq!((r2.goal_revision, r2.ordinal), (1, 2));
    claim_dispatch(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        &r2.request_id,
        1,
        1,
    )
    .await
    .unwrap();
    confirm_claim_before_transmit(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        &r2.request_id,
    )
    .await
    .unwrap();
    record_receipt(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        &r2.request_id,
        1,
        &started("run-b", "S1"),
    )
    .await
    .unwrap();
    transition_goal(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        goal_id,
        1,
        RunState::Dispatching,
        RunState::Running,
        None,
    )
    .await
    .unwrap();
    assert!(live(pool, goal_id).await);

    // The first send did run after all, and its receipts arrive late. Its start comes through
    // the dispatcher's atomic start, which keeps the evidence and refuses the start itself.
    let error = record_start(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        r1,
        1,
        "run-a",
        "S1",
    )
    .await
    .unwrap_err();
    assert_eq!(error.code(), "RECEIPT_OUT_OF_ORDER", "{error}");
    let error = record_receipt(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        r1,
        1,
        &settled("run-a", "S1"),
    )
    .await
    .unwrap_err();
    assert_eq!(error.code(), "RECEIPT_OUT_OF_ORDER", "{error}");
    let evidence: (
        String,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
    ) = sqlx::query_as(
        "SELECT state, run_id, provider_session_id, started_at, settled_at
             FROM supervisor_dispatches WHERE request_id = ?",
    )
    .bind(r1)
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(
        evidence.0, "uncertain",
        "the older dispatch never becomes live"
    );
    assert_eq!(
        evidence.1.as_deref(),
        Some("run-a"),
        "its run is kept as evidence"
    );
    assert_eq!(evidence.2.as_deref(), Some("S1"));
    assert!(evidence.3.is_some() && evidence.4.is_some());
    let binding = execution_binding_of(pool, goal_id).await.unwrap().unwrap();
    assert_eq!(binding.run_id.as_deref(), Some("run-b"));
    assert!(live(pool, goal_id).await, "run-b keeps the live-run marker");

    // The newer run settles normally and ends the live run.
    record_receipt(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        &r2.request_id,
        1,
        &settled("run-b", "S1"),
    )
    .await
    .unwrap();
    let binding = execution_binding_of(pool, goal_id).await.unwrap().unwrap();
    assert_eq!(binding.run_id, None);
    assert!(!live(pool, goal_id).await);
}

#[tokio::test]
async fn a_live_run_resumes_to_running_and_refuses_ready_and_new_claims() {
    let fixture = fixture().await;
    let pool = &fixture.pool;
    let admitted = admit(&fixture, "msg-1").await;
    let goal_id = admitted.goal_id.as_str();
    let r1 = admitted.dispatch_request_id.as_str();
    attach_session(pool, goal_id, 1, "S1").await.unwrap();
    claim_dispatch(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        r1,
        1,
        1,
    )
    .await
    .unwrap();
    record_receipt(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        r1,
        1,
        &started("run-a", "S1"),
    )
    .await
    .unwrap();
    transition_goal(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        goal_id,
        1,
        RunState::Dispatching,
        RunState::Running,
        None,
    )
    .await
    .unwrap();
    let paused = transition_goal(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        goal_id,
        1,
        RunState::Running,
        RunState::Paused,
        Some("owner paused"),
    )
    .await
    .unwrap();
    assert_eq!(paused.revision, 2);
    let to_ready = transition_goal(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        goal_id,
        2,
        RunState::Paused,
        RunState::Ready,
        None,
    )
    .await
    .unwrap_err();
    assert_eq!(to_ready.code(), "DISPATCH_IN_FLIGHT", "{to_ready}");
    let goal = goal_of(pool, goal_id).await.unwrap().unwrap();
    assert_eq!((goal.run_state, goal.revision), (RunState::Paused, 2));
    let resumed = transition_goal(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        goal_id,
        2,
        RunState::Paused,
        RunState::Running,
        None,
    )
    .await
    .unwrap();
    assert_eq!(
        (resumed.run_state, resumed.revision),
        (RunState::Running, 2)
    );

    // A late start for an owner-resolved uncertain dispatch, with no newer dispatch sent,
    // makes it the live run even though the goal is ready: no new claim, resume to running.
    let other = admit(&fixture, "msg-2").await;
    let other_goal = other.goal_id.as_str();
    attach_session(pool, other_goal, 1, "S2").await.unwrap();
    claim_dispatch(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        &other.dispatch_request_id,
        1,
        1,
    )
    .await
    .unwrap();
    record_receipt(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        &other.dispatch_request_id,
        1,
        &Receipt::Uncertain {
            code: "SEND_TIMEOUT".into(),
        },
    )
    .await
    .unwrap();
    transition_goal(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        other_goal,
        1,
        RunState::Dispatching,
        RunState::DeliveryUncertain,
        Some("SEND_TIMEOUT"),
    )
    .await
    .unwrap();
    let ready = resolve_uncertain_delivery(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        other_goal,
        1,
        RunState::DeliveryUncertain,
        None,
    )
    .await
    .unwrap();
    assert_eq!((ready.run_state, ready.revision), (RunState::Ready, 1));
    let next = enqueue_dispatch(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        other_goal,
        1,
        "Next step.",
    )
    .await
    .unwrap();
    assert_eq!(ready_dispatches(pool, 10).await.unwrap().len(), 1);
    let late = record_receipt(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        &other.dispatch_request_id,
        1,
        &started("run-c", "S2"),
    )
    .await
    .unwrap();
    assert_eq!(late.state, DispatchState::Started);
    assert!(late.owner_resolved_at.is_some());
    assert!(live(pool, other_goal).await);
    let busy = claim_dispatch(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        &next.request_id,
        1,
        1,
    )
    .await
    .unwrap_err();
    assert_eq!(busy.code(), "DISPATCH_IN_FLIGHT", "{busy}");
    assert_eq!(dispatch_state(pool, &next.request_id).await, "ready");
    assert!(ready_dispatches(pool, 10).await.unwrap().is_empty());
    let running = transition_goal(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        other_goal,
        1,
        RunState::Ready,
        RunState::Running,
        None,
    )
    .await
    .unwrap();
    assert_eq!(running.run_state, RunState::Running);
}

#[tokio::test]
async fn a_dispatch_claimed_before_an_owner_hold_is_released_before_transmit() {
    let fixture = fixture().await;
    let pool = &fixture.pool;
    let admitted = admit(&fixture, "msg-1").await;
    let goal_id = admitted.goal_id.as_str();
    let r1 = admitted.dispatch_request_id.as_str();
    // Claimed, and the owner's hold lands before the dispatcher's last check.
    claim_dispatch(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        r1,
        1,
        1,
    )
    .await
    .unwrap();

    let paused = transition_goal(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        goal_id,
        1,
        RunState::Dispatching,
        RunState::Paused,
        Some("owner paused"),
    )
    .await
    .unwrap();
    assert_eq!(paused.revision, 2);
    assert_eq!(
        dispatch_state(pool, r1).await,
        "claimed",
        "the hold leaves a claim alone: it may be in flight"
    );
    let released = confirm_claim_before_transmit(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        r1,
    )
    .await
    .unwrap_err();
    assert_eq!(released.code(), "SUPERSEDED", "{released}");
    assert_eq!(dispatch_state(pool, r1).await, "released");
    let goal = goal_of(pool, goal_id).await.unwrap().unwrap();
    assert_eq!((goal.run_state, goal.revision), (RunState::Paused, 2));
    assert_eq!(
        confirm_claim_before_transmit(
            pool,
            &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
            r1
        )
        .await
        .unwrap_err()
        .code(),
        "NOT_CLAIMABLE"
    );
    assert!(matches!(
        record_receipt(
            pool,
            &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
            r1,
            1,
            &Receipt::Accepted
        )
        .await,
        Err(SupervisorError::ReceiptOutOfOrder {
            from: DispatchState::Released,
            ..
        })
    ));

    // A correction during the claim releases it and hands the goal back to ready.
    let corrected = admit(&fixture, "msg-2").await;
    let corrected_goal = corrected.goal_id.as_str();
    claim_dispatch(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        &corrected.dispatch_request_id,
        1,
        1,
    )
    .await
    .unwrap();
    revise_goal(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        corrected_goal,
        1,
    )
    .await
    .unwrap();
    let released = confirm_claim_before_transmit(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        &corrected.dispatch_request_id,
    )
    .await
    .unwrap_err();
    assert_eq!(released.code(), "SUPERSEDED", "{released}");
    let goal = goal_of(pool, corrected_goal).await.unwrap().unwrap();
    assert_eq!((goal.run_state, goal.revision), (RunState::Ready, 2));
    let fresh = enqueue_dispatch(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        corrected_goal,
        2,
        "Corrected instruction.",
    )
    .await
    .unwrap();
    let claimed = claim_dispatch(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        &fresh.request_id,
        2,
        1,
    )
    .await
    .unwrap();
    assert_eq!(
        confirm_claim_before_transmit(
            pool,
            &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
            &fresh.request_id
        )
        .await
        .unwrap(),
        claimed,
        "an unchanged claim is confirmed as is"
    );

    // A generation change during the claim releases it too.
    let rebound = admit(&fixture, "msg-3").await;
    let rebound_goal = rebound.goal_id.as_str();
    claim_dispatch(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        &rebound.dispatch_request_id,
        1,
        1,
    )
    .await
    .unwrap();
    advance_generation(pool, rebound_goal, 1, Some("S9"))
        .await
        .unwrap();
    let released = confirm_claim_before_transmit(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        &rebound.dispatch_request_id,
    )
    .await
    .unwrap_err();
    assert_eq!(released.code(), "SUPERSEDED", "{released}");
    let goal = goal_of(pool, rebound_goal).await.unwrap().unwrap();
    assert_eq!((goal.run_state, goal.revision), (RunState::Ready, 1));
}

/// Review scenario A: an accepted dispatch is in flight, so neither a resume into ready nor a
/// claim nor a raw write can put a second dispatch on the busy worker.
#[tokio::test]
async fn scenario_a_an_accepted_dispatch_blocks_every_path_to_a_second_send() {
    let fixture = fixture().await;
    let pool = &fixture.pool;
    let admitted = admit(&fixture, "msg-1").await;
    let goal_id = admitted.goal_id.as_str();
    let r1 = admitted.dispatch_request_id.as_str();
    attach_session(pool, goal_id, 1, "S1").await.unwrap();
    claim_dispatch(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        r1,
        1,
        1,
    )
    .await
    .unwrap();
    confirm_claim_before_transmit(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        r1,
    )
    .await
    .unwrap();
    record_receipt(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        r1,
        1,
        &Receipt::Accepted,
    )
    .await
    .unwrap();
    transition_goal(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        goal_id,
        1,
        RunState::Dispatching,
        RunState::Degraded,
        Some("observer lost"),
    )
    .await
    .unwrap();
    let to_ready = transition_goal(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        goal_id,
        1,
        RunState::Degraded,
        RunState::Ready,
        None,
    )
    .await
    .unwrap_err();
    assert!(
        matches!(
            &to_ready,
            SupervisorError::DispatchInFlight { request_id, .. } if request_id == r1
        ),
        "{to_ready}"
    );
    let r2 = enqueue_dispatch(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        goal_id,
        1,
        "Second instruction.",
    )
    .await
    .unwrap();
    assert!(claim_dispatch(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        &r2.request_id,
        1,
        1
    )
    .await
    .is_err());
    assert!(ready_dispatches(pool, 10).await.unwrap().is_empty());
    let forced = sqlx::query(
        "UPDATE supervisor_dispatches SET state = 'claimed', claimed_at = 't' WHERE request_id = ?",
    )
    .bind(&r2.request_id)
    .execute(pool)
    .await;
    assert!(
        forced.is_err(),
        "the schema refuses a second dispatch in flight"
    );
    assert_eq!(dispatch_state(pool, &r2.request_id).await, "ready");

    // The accepted dispatch really starts: it becomes the live run.
    record_receipt(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        r1,
        1,
        &started("run-c", "S1"),
    )
    .await
    .unwrap();
    assert!(live(pool, goal_id).await);
    transition_goal(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        goal_id,
        1,
        RunState::Degraded,
        RunState::Running,
        None,
    )
    .await
    .unwrap();
    record_receipt(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        r1,
        1,
        &settled("run-c", "S1"),
    )
    .await
    .unwrap();
    transition_goal(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        goal_id,
        1,
        RunState::Running,
        RunState::Verifying,
        None,
    )
    .await
    .unwrap();
    transition_goal(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        goal_id,
        1,
        RunState::Verifying,
        RunState::Ready,
        None,
    )
    .await
    .unwrap();
    claim_dispatch(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        &r2.request_id,
        1,
        1,
    )
    .await
    .unwrap();
}

/// Review scenario B: a claim left unconfirmed across a pause blocks the resume until the
/// dispatcher releases it, and a stale confirm never reopens a goal whose newer claim is in
/// flight.
#[tokio::test]
async fn scenario_b_a_stale_confirm_never_reopens_a_goal_with_a_newer_claim() {
    let fixture = fixture().await;
    let pool = &fixture.pool;
    let admitted = admit(&fixture, "msg-1").await;
    let goal_id = admitted.goal_id.as_str();
    let r1 = admitted.dispatch_request_id.as_str();
    claim_dispatch(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        r1,
        1,
        1,
    )
    .await
    .unwrap();
    transition_goal(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        goal_id,
        1,
        RunState::Dispatching,
        RunState::Paused,
        None,
    )
    .await
    .unwrap();
    let blocked = transition_goal(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        goal_id,
        2,
        RunState::Paused,
        RunState::Ready,
        None,
    )
    .await
    .unwrap_err();
    assert_eq!(blocked.code(), "DISPATCH_IN_FLIGHT", "{blocked}");
    let released = confirm_claim_before_transmit(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        r1,
    )
    .await
    .unwrap_err();
    assert_eq!(released.code(), "SUPERSEDED");
    assert_eq!(dispatch_state(pool, r1).await, "released");
    transition_goal(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        goal_id,
        2,
        RunState::Paused,
        RunState::Ready,
        None,
    )
    .await
    .unwrap();
    let r2 = enqueue_dispatch(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        goal_id,
        2,
        "After the pause.",
    )
    .await
    .unwrap();
    claim_dispatch(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        &r2.request_id,
        2,
        1,
    )
    .await
    .unwrap();
    confirm_claim_before_transmit(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        &r2.request_id,
    )
    .await
    .unwrap();
    assert_eq!(
        confirm_claim_before_transmit(
            pool,
            &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
            r1
        )
        .await
        .unwrap_err()
        .code(),
        "NOT_CLAIMABLE"
    );
    let goal = goal_of(pool, goal_id).await.unwrap().unwrap();
    assert_eq!((goal.run_state, goal.revision), (RunState::Dispatching, 2));
    let r3 = enqueue_dispatch(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        goal_id,
        2,
        "A third instruction.",
    )
    .await
    .unwrap();
    assert!(claim_dispatch(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        &r3.request_id,
        2,
        1
    )
    .await
    .is_err());
    assert!(ready_dispatches(pool, 10).await.unwrap().is_empty());

    // Across a generation change the old claim is not in flight on the new generation, so a
    // newer claim can exist when the stale confirm arrives: the goal must stay dispatching.
    let other = admit(&fixture, "msg-2").await;
    let other_goal = other.goal_id.as_str();
    let q1 = other.dispatch_request_id.as_str();
    claim_dispatch(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        q1,
        1,
        1,
    )
    .await
    .unwrap();
    advance_generation(pool, other_goal, 1, Some("S9"))
        .await
        .unwrap();
    transition_goal(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        other_goal,
        1,
        RunState::Dispatching,
        RunState::Paused,
        None,
    )
    .await
    .unwrap();
    transition_goal(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        other_goal,
        2,
        RunState::Paused,
        RunState::Ready,
        None,
    )
    .await
    .unwrap();
    let q2 = enqueue_dispatch(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        other_goal,
        2,
        "On the new session.",
    )
    .await
    .unwrap();
    assert_eq!(q2.generation, 2);
    claim_dispatch(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        &q2.request_id,
        2,
        2,
    )
    .await
    .unwrap();
    let stale = confirm_claim_before_transmit(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        q1,
    )
    .await
    .unwrap_err();
    assert_eq!(stale.code(), "SUPERSEDED");
    let goal = goal_of(pool, other_goal).await.unwrap().unwrap();
    assert_eq!(
        goal.run_state,
        RunState::Dispatching,
        "the newer claim keeps the goal dispatching"
    );
    confirm_claim_before_transmit(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        &q2.request_id,
    )
    .await
    .unwrap();
}

/// Review scenario C: a resend released before transmission does not fence the original
/// dispatch, whose late start becomes the live run.
#[tokio::test]
async fn scenario_c_a_released_claim_does_not_hide_the_run_that_really_started() {
    let fixture = fixture().await;
    let pool = &fixture.pool;
    let admitted = admit(&fixture, "msg-1").await;
    let goal_id = admitted.goal_id.as_str();
    let r1 = admitted.dispatch_request_id.as_str();
    attach_session(pool, goal_id, 1, "S1").await.unwrap();
    claim_dispatch(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        r1,
        1,
        1,
    )
    .await
    .unwrap();
    confirm_claim_before_transmit(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        r1,
    )
    .await
    .unwrap();
    record_receipt(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        r1,
        1,
        &Receipt::Uncertain {
            code: "SEND_TIMEOUT".into(),
        },
    )
    .await
    .unwrap();
    transition_goal(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        goal_id,
        1,
        RunState::Dispatching,
        RunState::DeliveryUncertain,
        None,
    )
    .await
    .unwrap();
    resolve_uncertain_delivery(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        goal_id,
        1,
        RunState::DeliveryUncertain,
        None,
    )
    .await
    .unwrap();
    let r2 = enqueue_dispatch(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        goal_id,
        1,
        "Resend.",
    )
    .await
    .unwrap();
    claim_dispatch(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        &r2.request_id,
        1,
        1,
    )
    .await
    .unwrap();
    transition_goal(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        goal_id,
        1,
        RunState::Dispatching,
        RunState::Paused,
        None,
    )
    .await
    .unwrap();
    let released = confirm_claim_before_transmit(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        &r2.request_id,
    )
    .await
    .unwrap_err();
    assert_eq!(released.code(), "SUPERSEDED");
    assert_eq!(dispatch_state(pool, &r2.request_id).await, "released");

    let late = record_receipt(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        r1,
        1,
        &started("run-a", "S1"),
    )
    .await
    .unwrap();
    assert_eq!(late.state, DispatchState::Started);
    assert!(live(pool, goal_id).await);
    let binding = execution_binding_of(pool, goal_id).await.unwrap().unwrap();
    assert_eq!(binding.run_id.as_deref(), Some("run-a"));
    let to_ready = transition_goal(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        goal_id,
        2,
        RunState::Paused,
        RunState::Ready,
        None,
    )
    .await
    .unwrap_err();
    assert_eq!(to_ready.code(), "DISPATCH_IN_FLIGHT", "{to_ready}");
    transition_goal(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        goal_id,
        2,
        RunState::Paused,
        RunState::Running,
        None,
    )
    .await
    .unwrap();
    let r3 = enqueue_dispatch(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        goal_id,
        2,
        "A third instruction.",
    )
    .await
    .unwrap();
    assert!(claim_dispatch(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        &r3.request_id,
        2,
        1
    )
    .await
    .is_err());
    assert!(ready_dispatches(pool, 10).await.unwrap().is_empty());
}

#[tokio::test]
async fn a_restart_treats_an_unconfirmed_claim_as_uncertain() {
    let fixture = fixture().await;
    let pool = &fixture.pool;
    let admitted = admit(&fixture, "msg-1").await;
    let goal_id = admitted.goal_id.as_str();
    let r1 = admitted.dispatch_request_id.as_str();
    claim_dispatch(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        r1,
        1,
        1,
    )
    .await
    .unwrap();

    let changed = reconcile_claims_after_restart(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
    )
    .await
    .unwrap();
    assert_eq!(changed.len(), 1);
    assert_eq!(changed[0].request_id, r1);
    assert_eq!(changed[0].state, DispatchState::Uncertain);
    assert_eq!(
        changed[0].uncertain_code.as_deref(),
        Some(CLAIM_UNCONFIRMED_AT_RESTART)
    );
    assert!(changed[0].is_in_flight());
    let goal = goal_of(pool, goal_id).await.unwrap().unwrap();
    assert_eq!(
        (goal.run_state, goal.revision),
        (RunState::DeliveryUncertain, 1)
    );
    assert!(reconcile_claims_after_restart(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread()
    )
    .await
    .unwrap()
    .is_empty());
    assert_eq!(
        confirm_claim_before_transmit(
            pool,
            &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
            r1
        )
        .await
        .unwrap_err()
        .code(),
        "NOT_CLAIMABLE",
        "an unconfirmed claim is never transmitted after a restart"
    );
    let unresolved = transition_goal(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        goal_id,
        1,
        RunState::DeliveryUncertain,
        RunState::Ready,
        None,
    )
    .await
    .unwrap_err();
    assert_eq!(unresolved.code(), "DISPATCH_IN_FLIGHT");

    let ready = resolve_uncertain_delivery(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        goal_id,
        1,
        RunState::DeliveryUncertain,
        Some("owner resends"),
    )
    .await
    .unwrap();
    assert_eq!(ready.run_state, RunState::Ready);
    let resolved: Option<String> = sqlx::query_scalar(
        "SELECT owner_resolved_at FROM supervisor_dispatches WHERE request_id = ?",
    )
    .bind(r1)
    .fetch_one(pool)
    .await
    .unwrap();
    assert!(resolved.is_some());
    assert_eq!(
        dispatch_state(pool, r1).await,
        "uncertain",
        "its row is kept"
    );
    let resend = enqueue_dispatch(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        goal_id,
        1,
        "Resend.",
    )
    .await
    .unwrap();
    claim_dispatch(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        &resend.request_id,
        1,
        1,
    )
    .await
    .unwrap();
}

/// Exploration bounds: dispatches per goal and steps per ordering.
const WALK_DISPATCHES: usize = 2;
const WALK_DEPTH: usize = 8;
const WALK_SESSION: &str = "S1";

/// One event of the delivery protocol. Indexes name a goal's dispatches in creation order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Step {
    /// Claim the ready intent, writing one first if the goal has none.
    Claim,
    /// The dispatcher's last check; on success the dispatch is transmitted at once.
    Confirm(usize),
    Accepted(usize),
    Started(usize),
    /// A settle; a running goal then moves to verifying.
    Settled(usize),
    /// A failed or unobserved send; the goal then moves to delivery_uncertain.
    Uncertain(usize),
    Pause,
    /// Resume to running, else to ready.
    Resume,
    /// The owner resolves the uncertain delivery.
    Resolve,
    Restart,
}

/// What the walk observes of one dispatch: state, written for the current revision, run id,
/// owner-resolved.
#[derive(Clone, Debug)]
struct WalkRow {
    request_id: String,
    state: String,
    current: bool,
    run_id: Option<String>,
    resolved: bool,
}

impl WalkRow {
    fn in_flight(&self) -> bool {
        matches!(self.state.as_str(), "claimed" | "accepted" | "started")
            || (self.state == "uncertain" && !self.resolved)
    }
}

#[derive(Clone, Debug)]
struct WalkState {
    run_state: RunState,
    bound_run: Option<String>,
    rows: Vec<WalkRow>,
    /// Dispatches whose bytes left: confirmed and transmitted.
    transmitted: BTreeSet<usize>,
}

impl WalkState {
    /// Everything later steps can depend on; ids and timestamps are left out.
    fn fingerprint(&self) -> String {
        let rows: Vec<String> = self
            .rows
            .iter()
            .enumerate()
            .map(|(index, row)| {
                format!(
                    "{}/{}/{}/{}/{}",
                    row.state,
                    row.current,
                    row.run_id.as_deref().unwrap_or("-"),
                    row.resolved,
                    self.transmitted.contains(&index)
                )
            })
            .collect();
        format!(
            "{}|{}|{}",
            self.run_state,
            self.bound_run.as_deref().unwrap_or("-"),
            rows.join(",")
        )
    }

    fn candidates(&self) -> Vec<Step> {
        let mut steps = vec![Step::Pause, Step::Resume];
        if self.rows.len() < WALK_DISPATCHES || self.rows.iter().any(|row| row.state == "ready") {
            steps.push(Step::Claim);
        }
        for (index, row) in self.rows.iter().enumerate() {
            let sent = self.transmitted.contains(&index);
            if row.state == "claimed" && !sent {
                steps.push(Step::Confirm(index));
            }
            if sent && row.state != "settled" {
                steps.extend([
                    Step::Accepted(index),
                    Step::Started(index),
                    Step::Settled(index),
                    Step::Uncertain(index),
                ]);
            }
        }
        if self
            .rows
            .iter()
            .any(|row| row.state == "uncertain" && !row.resolved)
        {
            steps.push(Step::Resolve);
        }
        if self.rows.iter().any(|row| row.state == "claimed") {
            steps.push(Step::Restart);
        }
        steps
    }
}

/// True when the store refused the step; a storage error (a tripped constraint) fails the test:
/// every refusal must come from the protocol, not from the schema catching a bug.
fn refused<T>(outcome: Result<T, SupervisorError>, path: &[Step]) -> bool {
    match outcome {
        Ok(_) => false,
        Err(error) => {
            assert_ne!(error.code(), "STORAGE", "{path:?}: {error}");
            true
        }
    }
}

type WalkRowTuple = (String, String, i64, Option<String>, Option<String>);

async fn walk_rows(pool: &SqlitePool, goal_id: &str, revision: i64) -> Vec<WalkRow> {
    let rows: Vec<WalkRowTuple> = sqlx::query_as(
        "SELECT request_id, state, goal_revision, run_id, owner_resolved_at
         FROM supervisor_dispatches WHERE goal_id = ? ORDER BY id",
    )
    .bind(goal_id)
    .fetch_all(pool)
    .await
    .unwrap();
    rows.into_iter()
        .map(
            |(request_id, state, goal_revision, run_id, resolved)| WalkRow {
                request_id,
                state,
                current: goal_revision == revision,
                run_id,
                resolved: resolved.is_some(),
            },
        )
        .collect()
}

async fn apply_step(
    pool: &SqlitePool,
    goal_id: &str,
    step: Step,
    transmitted: &mut BTreeSet<usize>,
    path: &[Step],
) {
    let goal = goal_of(pool, goal_id).await.unwrap().unwrap();
    let rows = walk_rows(pool, goal_id, goal.revision).await;
    let (rev, state) = (goal.revision, goal.run_state);
    let rt = ferryx_hub::supervisor::SupervisorRuntime::of_test_thread();
    let run = |index: usize| format!("run-{index}");
    match step {
        Step::Claim => {
            let request_id = match rows.iter().find(|row| row.state == "ready") {
                Some(row) => Some(row.request_id.clone()),
                None => enqueue_dispatch(pool, &rt, goal_id, rev, "Next step.")
                    .await
                    .map(|dispatch| dispatch.request_id)
                    .map_err(|error| refused::<()>(Err(error), path))
                    .ok(),
            };
            if let Some(request_id) = request_id {
                refused(claim_dispatch(pool, &rt, &request_id, rev, 1).await, path);
            }
        }
        Step::Confirm(index) => {
            let outcome = confirm_claim_before_transmit(pool, &rt, &rows[index].request_id).await;
            if !refused(outcome, path) {
                transmitted.insert(index);
            }
        }
        Step::Accepted(index) => {
            let receipt = Receipt::Accepted;
            refused(
                record_receipt(pool, &rt, &rows[index].request_id, 1, &receipt).await,
                path,
            );
        }
        Step::Started(index) => {
            let receipt = started(&run(index), WALK_SESSION);
            refused(
                record_receipt(pool, &rt, &rows[index].request_id, 1, &receipt).await,
                path,
            );
        }
        Step::Settled(index) => {
            let receipt = settled(&run(index), WALK_SESSION);
            let outcome = record_receipt(pool, &rt, &rows[index].request_id, 1, &receipt).await;
            if !refused(outcome, path) && state == RunState::Running {
                let moved =
                    transition_goal(pool, &rt, goal_id, rev, state, RunState::Verifying, None);
                refused(moved.await, path);
            }
        }
        Step::Uncertain(index) => {
            let receipt = Receipt::Uncertain {
                code: "SEND_TIMEOUT".into(),
            };
            let outcome = record_receipt(pool, &rt, &rows[index].request_id, 1, &receipt).await;
            if !refused(outcome, path) && matches!(state, RunState::Dispatching | RunState::Running)
            {
                let to = RunState::DeliveryUncertain;
                refused(
                    transition_goal(pool, &rt, goal_id, rev, state, to, None).await,
                    path,
                );
            }
        }
        Step::Pause => {
            let outcome = transition_goal(pool, &rt, goal_id, rev, state, RunState::Paused, None);
            refused(outcome.await, path);
        }
        Step::Resume => {
            let running = transition_goal(pool, &rt, goal_id, rev, state, RunState::Running, None);
            if refused(running.await, path)
                && matches!(
                    state,
                    RunState::Paused | RunState::DeliveryUncertain | RunState::Verifying
                )
            {
                let ready = transition_goal(pool, &rt, goal_id, rev, state, RunState::Ready, None);
                refused(ready.await, path);
            }
        }
        Step::Resolve => {
            let outcome = resolve_uncertain_delivery(pool, &rt, goal_id, rev, state, None);
            refused(outcome.await, path);
        }
        Step::Restart => {
            refused(reconcile_claims_after_restart(pool, &rt).await, path);
        }
    }
}

/// The invariant, checked after the last step of an ordering.
async fn assert_delivery_invariant(
    pool: &SqlitePool,
    goal_id: &str,
    state: &WalkState,
    path: &[Step],
) {
    let in_flight: Vec<usize> = (0..state.rows.len())
        .filter(|index| state.rows[*index].in_flight())
        .collect();
    assert!(in_flight.len() <= 1, "{path:?}: in flight {in_flight:?}");
    let outstanding: Vec<usize> = state
        .transmitted
        .iter()
        .copied()
        .filter(|index| {
            let row = &state.rows[*index];
            row.state != "settled" && !(row.state == "uncertain" && row.resolved)
        })
        .collect();
    assert!(
        outstanding.len() <= 1,
        "{path:?}: transmitted and unsettled {outstanding:?}"
    );
    if let Some(index) = in_flight.first() {
        let claimable = ready_dispatches(pool, 100).await.unwrap();
        assert!(
            claimable.iter().all(|dispatch| dispatch.goal_id != goal_id),
            "{path:?}: claimable while {index} is in flight"
        );
        if state.run_state == RunState::Ready {
            assert_eq!(
                state.rows[*index].state, "started",
                "{path:?}: only a late live run may be in flight on a ready goal"
            );
        }
    }
}

/// Replays `path` on a fresh goal, checks the invariant after its last step, then cancels the
/// goal so it never shows up among later goals' claimable intents.
async fn walk(fixture: &Fixture, walk_id: usize, path: &[Step]) -> WalkState {
    let pool = &fixture.pool;
    let goal_id = admit(fixture, &format!("walk-{walk_id}")).await.goal_id;
    attach_session(pool, &goal_id, 1, WALK_SESSION)
        .await
        .unwrap();
    let mut transmitted = BTreeSet::new();
    for step in path {
        apply_step(pool, &goal_id, *step, &mut transmitted, path).await;
    }
    let goal = goal_of(pool, &goal_id).await.unwrap().unwrap();
    let binding = execution_binding_of(pool, &goal_id).await.unwrap().unwrap();
    let state = WalkState {
        run_state: goal.run_state,
        bound_run: binding.run_id,
        rows: walk_rows(pool, &goal_id, goal.revision).await,
        transmitted,
    };
    assert_delivery_invariant(pool, &goal_id, &state, path).await;
    transition_goal(
        pool,
        &ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
        &goal_id,
        goal.revision,
        goal.run_state,
        RunState::Cancelled,
        None,
    )
    .await
    .unwrap();
    state
}

/// Every ordering of claim, confirm, accepted, started, settled, uncertain, pause, resume,
/// owner resolution and restart over two dispatches, up to [`WALK_DEPTH`] steps, explored
/// breadth-first with orderings that reach an already seen state pruned. Deterministic.
#[tokio::test]
async fn every_bounded_event_ordering_keeps_at_most_one_dispatch_in_flight() {
    let fixture = fixture().await;
    let mut walks = 0;
    let root = walk(&fixture, walks, &[]).await;
    let mut seen = HashSet::from([root.fingerprint()]);
    let mut reached = vec![root.clone()];
    let mut frontier = vec![(Vec::<Step>::new(), root)];
    for _ in 0..WALK_DEPTH {
        let mut next = Vec::new();
        for (path, state) in &frontier {
            for step in state.candidates() {
                walks += 1;
                let mut child = path.clone();
                child.push(step);
                let observed = walk(&fixture, walks, &child).await;
                if seen.insert(observed.fingerprint()) {
                    reached.push(observed.clone());
                    next.push((child, observed));
                }
            }
        }
        frontier = next;
    }

    // The exploration reached the orderings the reviews found.
    let any_row = |wanted: &dyn Fn(&WalkRow) -> bool| {
        reached.iter().any(|state| state.rows.iter().any(wanted))
    };
    assert!(
        any_row(&|row: &WalkRow| row.state == "released"),
        "released claim"
    );
    assert!(
        any_row(&|row: &WalkRow| row.state == "started" && row.resolved),
        "late live run after an owner resolution"
    );
    assert!(
        any_row(&|row: &WalkRow| {
            row.state == "uncertain" && row.resolved && row.run_id.is_some()
        }),
        "late receipt kept as evidence only"
    );
    assert!(
        reached
            .iter()
            .any(|state| state.rows.len() == WALK_DISPATCHES && state.transmitted.len() == 2),
        "two transmitted dispatches"
    );
    assert!(seen.len() > 50, "explored only {} states", seen.len());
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
        if MERGED_INTO_ONE_MEMORY.contains(&table.as_str()) {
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
            "idx_supervisor_memory_sources_receipt",
            "idx_supervisor_questions_open",
            "idx_supervisor_requests_goal",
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
