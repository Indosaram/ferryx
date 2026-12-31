//! Test support: put an admitted goal in a phase with blocks, consistently.

use ferryx_hub_core::storage::WriteTx;
use ferryx_hub_core::supervisor::delivery::Revocations;
use sqlx::SqlitePool;

use crate::store::{load, write_effects, Context, StoreError};
use crate::{
    project_lane, Binding, Block, BlockKind, BlockRef, DispatchEnd, DispatchMark, Effect, Notice,
    NoticeKind, Phase, Releaser, RequestId, RunEnd, TextSource, Work,
};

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
