//! A database with the real migrations plus the cut-over fixture, and goals admitted into it.

#![allow(dead_code)]

use ferryx_hub_core::goals::contract::RequirementSpec;
use ferryx_hub_core::goals::types::GoalMode;
use ferryx_hub_core::storage::{self, WriteTx};
use ferryx_hub_core::supervisor::delivery::Revocations;
use ferryx_hub_core::supervisor::{
    AdmitRequest, BoundSession, ChannelProvider, ExecutionKind, ExecutionTarget,
};
use ferryx_hub_work::store::{self, Applied, Context, NewGoal, StoreError};
use ferryx_hub_work::{BlockKind, BlockRef, Command, Work};
use sqlx::SqlitePool;
use uuid::Uuid;

pub const NOW: i64 = 1_800_000_000_000;
pub const SUPERVISOR: &str = "00000000-0000-4000-8000-000000000001";
pub const PROJECT: &str = "00000000-0000-4000-8000-000000000002";
pub const OWNER: &str = "owner";

pub async fn schema(pool: &SqlitePool) {
    for script in [
        include_str!("../fixtures/work-core.sql"),
        include_str!("../fixtures/work-columns.sql"),
    ] {
        sqlx::raw_sql(script).execute(pool).await.expect("fixture");
    }
    for sql in [
        format!("INSERT INTO supervisor_identity(supervisor_id, owner_principal, created_at) VALUES('{SUPERVISOR}','{OWNER}','now')"),
        format!("INSERT INTO supervisor_projects(project_id, supervisor_id, name, repo_identity, created_at) VALUES('{PROJECT}','{SUPERVISOR}','p','r','now')"),
    ] {
        sqlx::query(&sql).execute(pool).await.expect("identity");
    }
}

pub async fn database() -> SqlitePool {
    let pool = storage::memory().await.expect("migrated database");
    schema(&pool).await;
    pool
}

/// The lane key is the head of the id, so the number goes there.
pub fn goal_uuid(n: u64) -> Uuid {
    Uuid::from_u128((u128::from(n) + 1) << 96 | 0x4000_8000_0000_0000_0000)
}

pub fn request(n: u64, body: &str) -> AdmitRequest {
    AdmitRequest {
        supervisor_id: SUPERVISOR.to_owned(),
        owner_principal: OWNER.to_owned(),
        source_adapter: ChannelProvider::CLI,
        source_message_id: format!("m{n}"),
        body: body.to_owned(),
        project_id: PROJECT.to_owned(),
        channel_binding_id: None,
        target: ExecutionTarget {
            kind: ExecutionKind::Pty,
            host_id: "local".to_owned(),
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
    }
}

pub struct Db {
    pub pool: SqlitePool,
    pub revocations: Revocations,
}

/// How a goal is admitted.
#[derive(Default, Clone)]
pub struct Admit {
    pub observed: bool,
    /// The owner chose a pane for work that is still to be sent.
    pub chosen: bool,
    pub blocks: Vec<(BlockKind, Option<BlockRef>)>,
}

impl Db {
    pub async fn new() -> Self {
        Self::over(database().await)
    }

    pub fn over(pool: SqlitePool) -> Self {
        Self {
            pool,
            revocations: Revocations::default(),
        }
    }

    pub fn context(&self, now_ms: i64) -> Context<'_> {
        Context {
            revocations: &self.revocations,
            now_ms,
            delivery: Some(("local", "abc123")),
        }
    }

    pub async fn try_admit(&self, n: u64, how: &Admit, now: i64) -> Result<Applied, StoreError> {
        let request = request(n, "body");
        let session = BoundSession {
            host_id: "local".to_owned(),
            session_id: format!("pane-{n}"),
        };
        let new = NewGoal {
            request: &request,
            goal_id: goal_uuid(n),
            source_message_id: &request.source_message_id,
            done_signals: "[]",
            session: (how.observed || how.chosen).then_some(&session),
            observed: how.observed,
            blocks: how.blocks.clone(),
        };
        let mut tx = self.pool.begin_write().await?;
        let (_, applied) = store::admit_in(&mut tx, &self.context(now), &new).await?;
        tx.commit().await?;
        Ok(applied)
    }

    pub async fn admit(&self, n: u64, how: &Admit) -> String {
        self.try_admit(n, how, NOW).await.expect("admitted");
        goal_uuid(n).to_string()
    }

    pub async fn part(&self, parent: &str, child: &str, position: u64) {
        sqlx::query(
            "INSERT INTO supervisor_goal_parts(child_goal_id, parent_goal_id, part_key, position)
             VALUES(?,?,?,?)",
        )
        .bind(child)
        .bind(parent)
        .bind(child)
        .bind(i64::try_from(position).expect("position"))
        .execute(&self.pool)
        .await
        .expect("part");
    }

    pub async fn apply(&self, goal: &str, command: Command) -> Result<Applied, StoreError> {
        store::apply(&self.pool, &self.context(NOW), goal, command).await
    }

    pub async fn load(&self, goal: &str) -> Work {
        let mut conn = self.pool.acquire().await.expect("connection");
        store::load(&mut conn, goal).await.expect("loaded")
    }

    /// Every row of every table, in a stable order.
    pub async fn dump(&self) -> Vec<String> {
        let mut conn = self.pool.acquire().await.expect("connection");
        let tables: Vec<String> = sqlx::query_scalar(
            "SELECT name FROM sqlite_master WHERE type = 'table'
               AND sql NOT LIKE 'CREATE VIRTUAL%' AND name <> 'test_fault' ORDER BY name",
        )
        .fetch_all(&mut *conn)
        .await
        .expect("tables");
        let mut rows = Vec::new();
        for table in tables {
            let columns: Vec<String> = sqlx::query_scalar("SELECT name FROM pragma_table_info(?)")
                .bind(&table)
                .fetch_all(&mut *conn)
                .await
                .expect("columns");
            let quoted = columns
                .iter()
                .map(|c| format!("quote(\"{c}\")"))
                .collect::<Vec<_>>()
                .join("||','||");
            let found: Vec<String> =
                sqlx::query_scalar(&format!("SELECT {quoted} FROM \"{table}\" ORDER BY 1"))
                    .fetch_all(&mut *conn)
                    .await
                    .expect("rows");
            rows.extend(found.into_iter().map(|row| format!("{table}: {row}")));
        }
        rows
    }

    /// Makes every write of the work tables count down, aborting the one that reaches zero.
    pub async fn arm_faults(&self) {
        let mut script = String::from(
            "CREATE TABLE test_fault(left_writes INTEGER NOT NULL); INSERT INTO test_fault VALUES(0);",
        );
        for table in [
            "supervisor_goals",
            "work_blocks",
            "work_outbox",
            "supervisor_dispatches",
            "supervisor_goal_runs",
            "supervisor_waits",
            "supervisor_execution_bindings",
            "supervisor_requests",
            "supervisor_run_usage",
            "supervisor_deliveries",
            "lanes",
            "lane_history",
            "lane_goal",
            "lane_goal_requirements",
            "hub_meta",
        ] {
            for operation in ["INSERT", "UPDATE", "DELETE"] {
                script.push_str(&format!(
                    "CREATE TRIGGER fault_{table}_{operation} BEFORE {operation} ON {table} BEGIN
                       UPDATE test_fault SET left_writes = left_writes - 1;
                       SELECT RAISE(ABORT, 'INJECTED') FROM test_fault WHERE left_writes = 0;
                     END;"
                ));
            }
        }
        sqlx::raw_sql(&script)
            .execute(&self.pool)
            .await
            .expect("fault triggers");
    }

    /// Aborts the `n`-th write from now; zero or less aborts none.
    pub async fn fail_at(&self, n: i64) {
        sqlx::query("UPDATE test_fault SET left_writes = ?")
            .bind(n)
            .execute(&self.pool)
            .await
            .expect("armed");
    }
}
