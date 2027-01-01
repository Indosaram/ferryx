//! Goals admitted into the real schema through the work store, for the routing tests.

use ferryx_hub_core::goals::contract::RequirementSpec;
use ferryx_hub_core::goals::types::GoalMode;
use ferryx_hub_core::storage::{self, WriteTx};
use ferryx_hub_core::supervisor::{
    AdmitRequest, BoundSession, ChannelProvider, ExecutionKind, ExecutionTarget,
};
use ferryx_hub_supervisor::supervisor::SupervisorRuntime;
use ferryx_hub_work::store::{self, Context, NewGoal};
use ferryx_hub_work::{Attempt, Command, RunOutcome, Work};
use sqlx::SqlitePool;
use uuid::Uuid;

pub const SUPERVISOR: &str = "00000000-0000-4000-8000-000000000001";
const PROJECT: &str = "00000000-0000-4000-8000-000000000002";
const OWNER: &str = "owner";

pub async fn database() -> SqlitePool {
    let pool = storage::memory().await.expect("database");
    for sql in [
        format!("INSERT INTO supervisor_identity(supervisor_id, owner_principal, created_at) VALUES('{SUPERVISOR}','{OWNER}','now')"),
        format!("INSERT INTO supervisor_projects(project_id, supervisor_id, name, repo_identity, created_at) VALUES('{PROJECT}','{SUPERVISOR}','p','r','now')"),
    ] {
        sqlx::query(&sql).execute(&pool).await.expect("identity");
    }
    pool
}

/// Admits goal `n` and returns its id.
pub async fn admit(pool: &SqlitePool, rt: &SupervisorRuntime, n: u64) -> String {
    admit_checked(pool, rt, n, "/tmp", "owner").await
}

/// Admits goal `n` to work in `cwd` with one requirement proven by `verifier`.
pub async fn admit_checked(
    pool: &SqlitePool,
    rt: &SupervisorRuntime,
    n: u64,
    cwd: &str,
    verifier: &str,
) -> String {
    admit_bound(pool, rt, n, cwd, verifier, None).await
}

/// [`admit_checked`], handed over to the observed session `session` when one is named.
pub async fn admit_bound(
    pool: &SqlitePool,
    rt: &SupervisorRuntime,
    n: u64,
    cwd: &str,
    verifier: &str,
    pane: Option<&str>,
) -> String {
    let session = pane.map(|pane| BoundSession {
        host_id: "local".to_owned(),
        session_id: pane.to_owned(),
    });
    let request = AdmitRequest {
        supervisor_id: SUPERVISOR.to_owned(),
        owner_principal: OWNER.to_owned(),
        source_adapter: ChannelProvider::CLI,
        source_message_id: format!("m{n}"),
        body: "body".to_owned(),
        project_id: PROJECT.to_owned(),
        channel_binding_id: None,
        target: ExecutionTarget {
            kind: ExecutionKind::Pty,
            host_id: "local".to_owned(),
        },
        title: "title".to_owned(),
        cwd: cwd.to_owned(),
        instruction: "do it".to_owned(),
        requirements: vec![RequirementSpec {
            id: "r1".to_owned(),
            text: "it works".to_owned(),
            verifier: verifier.to_owned(),
        }],
        mode: GoalMode::Full,
        turn_limit: 2,
        operation_grant: Vec::new(),
    };
    // The lane key is the head of the id, so the number goes there.
    let goal_id = Uuid::from_u128((u128::from(n) + 1) << 96 | 0x4000_8000_0000_0000_0000);
    let new = NewGoal {
        request: &request,
        goal_id,
        source_message_id: &request.source_message_id,
        done_signals: "[]",
        session: session.as_ref(),
        observed: session.is_some(),
        blocks: Vec::new(),
    };
    let context = Context {
        revocations: rt.revocations(),
        now_ms: chrono::Utc::now().timestamp_millis(),
        delivery: None,
    };
    let mut tx = pool.begin_write().await.expect("write");
    store::admit_in(&mut tx, &context, &new)
        .await
        .expect("admitted");
    tx.commit().await.expect("commit");
    goal_id.to_string()
}

pub async fn apply(pool: &SqlitePool, rt: &SupervisorRuntime, goal: &str, command: Command) {
    let context = Context {
        revocations: rt.revocations(),
        now_ms: chrono::Utc::now().timestamp_millis(),
        delivery: None,
    };
    store::apply(pool, &context, goal, command)
        .await
        .expect("applied");
}

/// Runs the queued goal to a successful end, which leaves it in checking.
pub async fn run_to_checking(pool: &SqlitePool, rt: &SupervisorRuntime, goal: &str) -> Work {
    let claim = Command::Claim {
        run_id: format!("run-{}", Uuid::new_v4()),
        harness_id: "omo".to_owned(),
        account_id: String::new(),
    };
    apply(pool, rt, goal, claim).await;
    let started = Command::Started {
        attempt: attempt(&load(pool, goal).await),
        session: "s".to_owned(),
    };
    apply(pool, rt, goal, started).await;
    let ended = Command::RunEnded {
        attempt: attempt(&load(pool, goal).await),
        outcome: RunOutcome::Ok {
            response: "all done".to_owned(),
            waits: Vec::new(),
        },
        usage: None,
    };
    apply(pool, rt, goal, ended).await;
    load(pool, goal).await
}

fn attempt(work: &Work) -> Attempt {
    let dispatch = work.attempt().expect("attempt");
    Attempt {
        request: dispatch.request,
        generation: dispatch.generation,
        run_id: dispatch.run_id.clone().expect("run"),
    }
}

pub async fn load(pool: &SqlitePool, goal_id: &str) -> Work {
    let mut conn = pool.acquire().await.expect("connection");
    store::load(&mut conn, goal_id).await.expect("loaded")
}
