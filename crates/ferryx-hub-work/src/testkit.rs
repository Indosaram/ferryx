//! Test support: admit a goal and put it in a phase with blocks, consistently.

use std::borrow::Cow;
use std::path::Path;

use ferryx_hub_core::goals::contract::RequirementSpec;
use ferryx_hub_core::goals::types::GoalMode;
use ferryx_hub_core::storage::WriteTx;
use ferryx_hub_core::supervisor::delivery::Revocations;
use ferryx_hub_core::supervisor::{
    AdmitRequest, ChannelProvider, Dispatch, ExecutionKind, ExecutionTarget,
};
use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
use sqlx::{Row, SqlitePool};
use uuid::Uuid;

use crate::store::{admit_in, load, write_effects, Context, NewGoal, StoreError};
use crate::{
    project_lane, Binding, Block, BlockKind, BlockRef, DispatchEnd, DispatchMark, Effect, Evidence,
    Notice, NoticeKind, Phase, Releaser, RequestId, RunEnd, TextSource, Work,
};

/// The last migration of a build without the work core.
const BEFORE_WORK_CORE: i64 = 979;

/// The unsent instructions of goals that are ready for them, oldest first.
///
/// # Errors
/// Storage errors, and a stored state this build does not know.
pub async fn ready_dispatches(pool: &SqlitePool, limit: u32) -> Result<Vec<Dispatch>, StoreError> {
    let rows = sqlx::query(
        "SELECT d.* FROM supervisor_dispatches d JOIN supervisor_goals g ON g.goal_id = d.goal_id
          WHERE d.state = 'ready' AND g.run_state = 'ready'
            AND g.request_revision = d.goal_revision
            AND NOT EXISTS(
              SELECT 1 FROM supervisor_dispatches sent
                JOIN supervisor_execution_bindings b
                  ON b.goal_id = sent.goal_id AND b.generation = sent.generation
               WHERE sent.goal_id = d.goal_id
                 AND (sent.state IN ('claimed','accepted','started')
                      OR (sent.state = 'uncertain' AND sent.owner_resolved_at IS NULL)))
          ORDER BY d.created_at, d.id LIMIT ?",
    )
    .bind(i64::from(limit))
    .fetch_all(pool)
    .await?;
    rows.iter()
        .map(|row| {
            Ok(Dispatch {
                id: row.try_get("id")?,
                goal_id: row.try_get("goal_id")?,
                goal_revision: row.try_get("goal_revision")?,
                ordinal: row.try_get("ordinal")?,
                request_id: row.try_get("request_id")?,
                generation: row.try_get("generation")?,
                instruction: row.try_get("instruction")?,
                state: row.try_get::<String, _>("state")?.parse()?,
                run_id: row.try_get("run_id")?,
                provider_session_id: row.try_get("provider_session_id")?,
                uncertain_code: row.try_get("uncertain_code")?,
                claimed_at: row.try_get("claimed_at")?,
                accepted_at: row.try_get("accepted_at")?,
                started_at: row.try_get("started_at")?,
                settled_at: row.try_get("settled_at")?,
                uncertain_at: row.try_get("uncertain_at")?,
                owner_resolved_at: row.try_get("owner_resolved_at")?,
                created_at: row.try_get("created_at")?,
            })
        })
        .collect()
}

/// Stores a delivery that waits, without the completion that stores one.
///
/// # Errors
/// Storage errors.
pub async fn queue_delivery(
    pool: &SqlitePool,
    goal_id: &str,
    mode: &str,
    head: &str,
) -> Result<(), sqlx::Error> {
    let now = ferryx_hub_core::storage::now_rfc3339();
    sqlx::query(
        "INSERT INTO supervisor_deliveries(goal_id, mode, state, head, created_at, updated_at)
         VALUES(?1, ?2, 'pending', ?3, ?4, ?4) ON CONFLICT(goal_id) DO NOTHING",
    )
    .bind(goal_id)
    .bind(mode)
    .bind(head)
    .bind(now)
    .execute(pool)
    .await?;
    Ok(())
}

/// Creates the database at `path` as a build without the work core leaves it, on one connection.
///
/// # Errors
/// Storage and migration errors.
pub async fn old_database(path: &Path) -> Result<SqlitePool, sqlx::Error> {
    let options = SqliteConnectOptions::new()
        .filename(path)
        .create_if_missing(true)
        .foreign_keys(true);
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(options)
        .await?;
    let migrator = sqlx::migrate::Migrator {
        migrations: Cow::Owned(
            ferryx_hub_core::storage::migrator()
                .iter()
                .filter(|migration| migration.version <= BEFORE_WORK_CORE)
                .cloned()
                .collect(),
        ),
        ..sqlx::migrate::Migrator::DEFAULT
    };
    migrator.run(&pool).await?;
    Ok(pool)
}

/// Admits one goal through the store, under the hub's supervisor and its first project (both
/// created when the database has none). `name` is the source message id and the title.
///
/// # Errors
/// What admission refuses, and storage errors.
pub async fn admit(pool: &SqlitePool, name: &str) -> Result<Work, StoreError> {
    admit_as(pool, name, |_| {}).await
}

/// [`admit`] with the request changed by `adjust`.
///
/// # Errors
/// What admission refuses, and storage errors.
pub async fn admit_as(
    pool: &SqlitePool,
    name: &str,
    adjust: impl FnOnce(&mut AdmitRequest),
) -> Result<Work, StoreError> {
    let revocations = Revocations::default();
    let context = Context {
        revocations: &revocations,
        now_ms: chrono::Utc::now().timestamp_millis(),
        delivery: None,
    };
    let mut tx = pool.begin_write().await?;
    sqlx::query(
        "INSERT INTO supervisor_identity(supervisor_id, owner_principal, created_at)
         SELECT ?, 'owner', 'now' WHERE NOT EXISTS(SELECT 1 FROM supervisor_identity)",
    )
    .bind(Uuid::new_v4().to_string())
    .execute(&mut *tx)
    .await?;
    let (supervisor_id, owner_principal): (String, String) =
        sqlx::query_as("SELECT supervisor_id, owner_principal FROM supervisor_identity LIMIT 1")
            .fetch_one(&mut *tx)
            .await?;
    sqlx::query(
        "INSERT INTO supervisor_projects(project_id, supervisor_id, name, repo_identity, created_at)
         SELECT ?1, ?2, 'testkit', 'testkit', 'now'
          WHERE NOT EXISTS(SELECT 1 FROM supervisor_projects WHERE supervisor_id = ?2)",
    )
    .bind(Uuid::new_v4().to_string())
    .bind(&supervisor_id)
    .execute(&mut *tx)
    .await?;
    let project_id: String = sqlx::query_scalar(
        "SELECT project_id FROM supervisor_projects WHERE supervisor_id = ? LIMIT 1",
    )
    .bind(&supervisor_id)
    .fetch_one(&mut *tx)
    .await?;
    let mut request = AdmitRequest {
        supervisor_id,
        owner_principal,
        source_adapter: ChannelProvider::CLI,
        source_message_id: name.to_owned(),
        body: name.to_owned(),
        project_id,
        channel_binding_id: None,
        target: ExecutionTarget {
            kind: ExecutionKind::Pty,
            host_id: "local".to_owned(),
        },
        title: name.to_owned(),
        cwd: "/tmp".to_owned(),
        instruction: name.to_owned(),
        requirements: vec![RequirementSpec {
            id: "r1".to_owned(),
            text: "it works".to_owned(),
            verifier: "owner".to_owned(),
        }],
        mode: GoalMode::Full,
        turn_limit: 2,
        operation_grant: Vec::new(),
    };
    adjust(&mut request);
    let goal_id = Uuid::new_v4();
    let new = NewGoal {
        request: &request,
        goal_id,
        source_message_id: name,
        done_signals: "[]",
        session: None,
        observed: false,
        blocks: Vec::new(),
    };
    admit_in(&mut tx, &context, &new).await?;
    let work = load(&mut tx, &goal_id.to_string()).await?;
    tx.commit().await?;
    Ok(work)
}

/// Brings the goal to `phase` with exactly `blocks` open, with the dispatch, run, binding, lane
/// and notice rows that state has after real commands. A goal that is done or cancelled cannot
/// be put anywhere else.
///
/// # Errors
/// An unknown goal, or a state the schema refuses.
pub async fn put(
    pool: &SqlitePool,
    goal_id: &str,
    phase: Phase,
    blocks: &[(BlockKind, Option<BlockRef>)],
) -> Result<Work, StoreError> {
    let revocations = Revocations::default();
    let context = Context {
        revocations: &revocations,
        now_ms: chrono::Utc::now().timestamp_millis(),
        delivery: None,
    };
    let mut tx = pool.begin_write().await?;
    let mut put = Put {
        work: load(&mut tx, goal_id).await?,
        effects: Vec::new(),
        now: context.now_ms,
    };
    put.clear();
    put.reach(phase);
    put.open(blocks);
    write_effects(&mut tx, &context, &put.work, &put.effects).await?;
    let work = load(&mut tx, goal_id).await?;
    tx.commit().await?;
    Ok(work)
}

/// [`put`] the goal where the generated `run_state` column reads `shown`. `completed` and
/// `cancelled` cannot be left again.
///
/// # Errors
/// An unknown goal or state name, or a state the schema refuses.
pub async fn show(pool: &SqlitePool, goal_id: &str, shown: &str) -> Result<Work, StoreError> {
    let (phase, block) = match shown {
        "ready" => (Phase::Queued, None),
        "dispatching" => (Phase::Sending, None),
        "running" => (Phase::Running, None),
        "verifying" => (Phase::Checking, None),
        "completed" => (Phase::Done, None),
        "cancelled" => (Phase::Cancelled, None),
        "checker_unavailable" => (Phase::Checking, Some(BlockKind::CheckerUnavailable)),
        "waiting_children" => (Phase::Checking, Some(BlockKind::ChildGoal)),
        "waiting_event" => (Phase::Checking, Some(BlockKind::ExternalEvent)),
        "awaiting_owner" => (Phase::Running, Some(BlockKind::OwnerDecision)),
        "paused" => (Phase::Running, Some(BlockKind::OwnerPause)),
        "degraded" => (Phase::Running, Some(BlockKind::HostUnreachable)),
        "delivery_uncertain" => (Phase::Running, Some(BlockKind::UnknownSend)),
        _ => {
            return Err(StoreError::Supervisor(
                ferryx_hub_core::supervisor::SupervisorError::Invalid(format!(
                    "no such run state: {shown}"
                )),
            ))
        }
    };
    let blocks: Vec<_> = block.into_iter().map(|kind| (kind, None)).collect();
    put(pool, goal_id, phase, &blocks).await
}

struct Put {
    work: Work,
    effects: Vec<Effect>,
    now: i64,
}

impl Put {
    fn emit(&mut self, effect: Effect) {
        self.work.apply(&effect);
        self.effects.push(effect);
    }

    /// Ends whatever is open, leaving a queued goal without blocks, run or attempt.
    fn clear(&mut self) {
        for block in self.work.blocks.clone() {
            self.emit(Effect::CloseBlock { id: block.id });
        }
        if let Some(run) = self.work.run.clone() {
            self.emit(Effect::EndRun {
                run_id: run.run_id,
                end: RunEnd::Interrupted(None),
            });
        }
        if let Some(request) = self.work.attempt().map(|d| d.request) {
            self.emit(Effect::CloseDispatch {
                request,
                end: DispatchEnd::Superseded,
            });
        }
        if self.work.binding.is_some() {
            self.emit(Effect::Unbind);
        }
    }

    fn reach(&mut self, phase: Phase) {
        let request = match self.work.ready() {
            Some(ready) => ready.request,
            None => {
                let request = RequestId {
                    revision: self.work.request_revision,
                    ordinal: self.work.next_ordinal,
                };
                let compose = vec![TextSource::New("test".to_owned())];
                self.emit(Effect::CreateDispatch { request, compose });
                request
            }
        };
        let run_id = format!(
            "testkit-{}-{}",
            self.work.goal_id,
            self.work.run_attempts + 1
        );
        let session = "testkit-session".to_owned();
        if !matches!(phase, Phase::Queued | Phase::Cancelled) {
            self.emit(Effect::ClaimDispatch {
                request,
                run_id: run_id.clone(),
                generation: self.work.generation,
                earlier: Vec::new(),
            });
            self.emit(Effect::OpenRun {
                run_id: run_id.clone(),
                request,
                harness_id: "testkit".to_owned(),
                account_id: String::new(),
                attempt: self.work.run_attempts + 1,
            });
            self.emit(Effect::AttemptRevision(self.work.request_revision));
        }
        if matches!(phase, Phase::Running | Phase::Checking | Phase::Done) {
            self.emit(Effect::Bind(Binding {
                session: session.clone(),
                request,
                observed: false,
            }));
            self.emit(Effect::SetDispatch {
                request,
                to: DispatchMark::Started {
                    run_id: run_id.clone(),
                    session: session.clone(),
                },
            });
            self.emit(Effect::StartRun {
                run_id: run_id.clone(),
            });
            self.emit(Effect::EverSent);
        }
        if matches!(phase, Phase::Checking | Phase::Done) {
            self.emit(Effect::EndRun {
                run_id: run_id.clone(),
                end: RunEnd::Succeeded {
                    response: Some("test".to_owned()),
                },
            });
            self.emit(Effect::CloseDispatch {
                request,
                end: DispatchEnd::Settled { run_id, session },
            });
        }
        if phase == Phase::Cancelled {
            self.emit(Effect::CloseDispatch {
                request,
                end: DispatchEnd::Superseded,
            });
        }
        if phase == Phase::Done {
            self.emit(Effect::Evidence(Evidence {
                id: "testkit".to_owned(),
                request_revision: self.work.request_revision,
            }));
        }
        self.emit(Effect::Phase(phase));
        let deadline = match phase {
            Phase::Sending => Some(crate::limits::SENDING_DEADLINE_MS),
            Phase::Running => Some(crate::limits::RUNNING_WALL_DEADLINE_MS),
            Phase::Checking => Some(crate::limits::CHECKING_DEADLINE_MS),
            Phase::Queued | Phase::Done | Phase::Cancelled => None,
        };
        self.emit(Effect::Deadline(deadline.map(|ms| self.now + ms)));
    }

    fn open(&mut self, blocks: &[(BlockKind, Option<BlockRef>)]) {
        for (kind, reference) in blocks {
            let id = self.work.next_block_id;
            let key = format!("{}:{}:{id}", self.work.goal_id, self.work.revision);
            let clocked = kind.releaser() != Releaser::Owner || *kind == BlockKind::SetupMissing;
            self.emit(Effect::OpenBlock(Block {
                id,
                kind: *kind,
                reference: reference.clone(),
                opened_at_ms: self.now,
                escalate_at_ms: clocked.then_some(self.now + crate::limits::CAPACITY_LIMIT_MS),
                told_at_ms: kind.is_owner_notified().then_some(self.now),
                reminded: false,
                notice_key: (kind.releaser() == Releaser::Owner).then(|| key.clone()),
            }));
            if kind.is_owner_notified() {
                self.emit(Effect::Notice(Notice {
                    key,
                    kind: NoticeKind::Block(*kind),
                    at_ms: self.now,
                }));
            }
        }
        let lane = project_lane(&self.work, self.now);
        self.emit(Effect::Lane(lane));
    }
}
