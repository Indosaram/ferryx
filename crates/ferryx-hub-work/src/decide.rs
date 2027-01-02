//! `decide`: the whole transition function. Each command emits effects in the order a store
//! writes them; the rules that hold after every commit are applied once, at the end.

mod check;
mod owner;
mod run;
mod send;

use crate::effect::{Change, DispatchMark, Effect};
use crate::limits;
use crate::model::{
    Attempt, Block, BlockKind, BlockRef, CancelCause, Command, DispatchEnd, DispatchState, Notice,
    NoticeKind, Phase, Refusal, Releaser, RequestId, TextSource, Work,
};
use crate::project::project_lane;

/// # Errors
/// A [`Refusal`] when the command is stale or not valid now; nothing is to be written then.
pub fn decide(work: &Work, command: &Command, now: i64) -> Result<Change, Refusal> {
    if work.phase.is_final() {
        return Err(Refusal::InvalidPhase(work.phase));
    }
    if (work.revision == 0) != matches!(command, Command::Admit { .. }) {
        return Err(Refusal::InvalidCommand("admit is only for a new goal"));
    }
    let mut tx = Tx {
        work: work.clone(),
        effects: Vec::new(),
        now,
    };
    match command {
        Command::Admit {
            instruction,
            observed,
            chosen,
            blocks,
        } => send::admit(
            &mut tx,
            instruction,
            (observed.as_deref(), chosen.as_deref()),
            blocks,
        )?,
        Command::Claim {
            run_id,
            harness_id,
            account_id,
        } => send::claim(&mut tx, run_id, harness_id, account_id)?,
        Command::NotSent { attempt, reason } => send::not_sent(&mut tx, attempt, *reason)?,
        Command::Started { attempt, session } => send::started(&mut tx, attempt, session)?,
        Command::SendUnknown { attempt, code } => send::send_unknown(&mut tx, attempt, code)?,
        Command::Steer { harness_can_steer } => send::steer(&mut tx, *harness_can_steer)?,
        Command::Steered { attempt } => send::steered(&mut tx, attempt)?,
        Command::SteerUnknown { attempt, code } => {
            send::steer_unknown(&mut tx, attempt, code)?;
        }
        Command::SteerRefused { attempt } => send::steer_refused(&mut tx, attempt)?,
        Command::Asked { attempt, detail } => run::asked(&mut tx, attempt, detail.as_deref())?,
        Command::RunEnded {
            attempt,
            outcome,
            usage,
        } => run::ended(&mut tx, attempt, outcome, *usage)?,
        Command::ObservedEnded {
            request,
            generation,
            pane_gone,
        } => run::observed_ended(&mut tx, *request, *generation, *pane_gone)?,
        Command::DependencyEnded { dependency, failed } => {
            run::dependency_ended(&mut tx, dependency, *failed)?;
        }
        Command::CheckPassed {
            request_revision,
            evidence_id,
        } => check::passed(&mut tx, *request_revision, evidence_id)?,
        Command::CheckFailed {
            request_revision,
            correction,
        } => check::failed(&mut tx, *request_revision, correction)?,
        Command::Finish { request_revision } => check::finish(&mut tx, *request_revision)?,
        Command::Overdue { block_id } => check::overdue(&mut tx, *block_id)?,
        Command::OpenBlock {
            kind,
            reference,
            detail,
        } => {
            owner::open_block(&mut tx, *kind, reference.as_ref())?;
            if let Some(detail) = detail {
                tx.explain(*kind, reference.as_ref(), detail);
            }
        }
        Command::CloseBlock { kind, reference } => {
            owner::close_block(&mut tx, *kind, reference.as_ref())?;
        }
        Command::ClockRetry => owner::clock_retry(&mut tx)?,
        Command::ReleasePartHold { reference } => {
            owner::release_part_hold(&mut tx, reference.as_ref())?;
        }
        Command::Pause { revision } => owner::pause(&mut tx, *revision)?,
        Command::Resume { revision } => owner::resume(&mut tx, *revision)?,
        Command::Correct { revision, text } => owner::correct(&mut tx, *revision, text)?,
        Command::Retry {
            revision,
            grant_present,
        } => owner::retry(&mut tx, *revision, *grant_present)?,
        Command::Approve {
            revision,
            grant_present,
        } => owner::approve(&mut tx, *revision, *grant_present)?,
        Command::Answer {
            revision,
            request,
            text,
        } => owner::answer(&mut tx, *revision, *request, text)?,
        Command::ResolveSend {
            revision,
            resolution,
        } => owner::resolve_send(&mut tx, *revision, *resolution)?,
        Command::Cancel {
            revision,
            cause,
            cancelled_with,
        } => owner::cancel(&mut tx, *revision, *cause, cancelled_with)?,
    }
    if !tx.effects.is_empty() {
        tx.settle(work, command);
    }
    Ok(Change {
        effects: tx.effects,
        next: tx.work,
    })
}

/// The command in progress: the work as the effects so far leave it.
struct Tx {
    work: Work,
    effects: Vec<Effect>,
    now: i64,
}

impl Tx {
    fn emit(&mut self, effect: Effect) {
        self.work.apply(&effect);
        self.effects.push(effect);
    }

    fn require_phase(&self, phase: Phase) -> Result<(), Refusal> {
        if self.work.phase == phase {
            Ok(())
        } else {
            Err(Refusal::InvalidPhase(self.work.phase))
        }
    }

    fn enter(&mut self, phase: Phase) {
        let deadline = match phase {
            Phase::Sending => Some(limits::SENDING_DEADLINE_MS),
            Phase::Running => Some(limits::RUNNING_WALL_DEADLINE_MS),
            Phase::Checking => Some(limits::CHECKING_DEADLINE_MS),
            Phase::Queued | Phase::Done | Phase::Cancelled => None,
        };
        self.emit(Effect::Phase(phase));
        self.emit(Effect::Deadline(
            deadline.map(|ms| self.now.saturating_add(ms)),
        ));
    }

    /// Checking, or back to the queue when the attempt did not carry the latest request.
    fn enter_after_attempt(&mut self, undelivered: bool) {
        if undelivered || self.work.attempt_revision < self.work.request_revision {
            self.enter(Phase::Queued);
        } else {
            self.enter(Phase::Checking);
        }
    }

    /// Opens a block unless the same one is open already.
    fn open(&mut self, kind: BlockKind, reference: Option<BlockRef>) {
        if self
            .work
            .blocks
            .iter()
            .any(|b| b.kind == kind && b.reference == reference)
        {
            return;
        }
        let limit = match kind {
            BlockKind::HostUnreachable => {
                Some(limits::effective_ms(limits::HOST_UNREACHABLE_LIMIT_MS))
            }
            BlockKind::ChildGoal => Some(limits::effective_ms(limits::CHILD_GOAL_LIMIT_MS)),
            BlockKind::ExternalEvent => Some(limits::effective_ms(limits::EXTERNAL_EVENT_LIMIT_MS)),
            BlockKind::Capacity => Some(limits::effective_ms(limits::CAPACITY_LIMIT_MS)),
            BlockKind::CheckerUnavailable => Some(limits::CHECKER_UNAVAILABLE_LIMIT_MS),
            BlockKind::ObjectionWindow => Some(if self.work.parent.is_some() {
                limits::PLAN_PART_OBJECTION_WINDOW_MS
            } else {
                limits::OBJECTION_WINDOW_MS
            }),
            BlockKind::SetupMissing => Some(limits::SETUP_MISSING_RETRY_INTERVAL_MS),
            BlockKind::OwnerPause
            | BlockKind::CeilingPause
            | BlockKind::UnknownSend
            | BlockKind::OwnerDecision
            | BlockKind::WorkerQuestion
            | BlockKind::LimitReached
            | BlockKind::GrantMissing
            | BlockKind::RunFailed => None,
        };
        self.emit(Effect::OpenBlock(Block {
            id: self.work.next_block_id,
            kind,
            reference,
            opened_at_ms: self.now,
            escalate_at_ms: limit.map(|ms| self.now.saturating_add(ms)),
            told_at_ms: kind.is_owner_notified().then_some(self.now),
            reminded: false,
            // The key carries the revision the commit leaves behind; `settle` writes it.
            notice_key: None,
        }));
    }

    /// Keeps the display text of the block of this kind and reference, open or opening.
    fn explain(&mut self, kind: BlockKind, reference: Option<&BlockRef>, detail: &str) {
        let same = |b: &Block| b.kind == kind && b.reference.as_ref() == reference;
        let opening = self.effects.iter().find_map(|effect| match effect {
            Effect::OpenBlock(block) if same(block) => Some(block.id),
            _ => None,
        });
        let open = self.work.blocks.iter().find(|b| same(b));
        if let Some(id) = opening.or_else(|| open.map(|b| b.id)) {
            self.emit(Effect::Explain {
                id,
                detail: detail.to_owned(),
            });
        }
    }

    /// A send that arrived ends the run of refusals.
    fn sent(&mut self) {
        self.emit(Effect::EverSent);
        if self.work.refusals > 0 {
            self.emit(Effect::Counters {
                refusals: 0,
                rework: self.work.rework,
                setup_retries: self.work.setup_retries,
            });
        }
    }

    /// Closes every open block the predicate picks.
    fn close_where(&mut self, pick: impl Fn(&Block) -> bool) {
        let ids: Vec<u64> = self
            .work
            .blocks
            .iter()
            .filter(|b| pick(b))
            .map(|b| b.id)
            .collect();
        for id in ids {
            self.emit(Effect::CloseBlock { id });
        }
    }

    fn close(&mut self, kind: BlockKind) {
        self.close_where(|b| b.kind == kind);
    }

    fn close_live_question(&mut self) {
        self.close_where(|b| {
            b.kind == BlockKind::WorkerQuestion && matches!(b.reference, Some(BlockRef::Request(_)))
        });
    }

    /// The session the live worker or the handed-over pane runs in.
    fn session(&self) -> Result<String, Refusal> {
        self.work
            .binding
            .as_ref()
            .map(|b| b.session.clone())
            .ok_or(Refusal::NoWorkerSession)
    }

    fn start_dispatch(&mut self, request: RequestId, run_id: &str) -> Result<(), Refusal> {
        let to = DispatchMark::Started {
            run_id: run_id.to_owned(),
            session: self.session()?,
        };
        self.emit(Effect::SetDispatch { request, to });
        Ok(())
    }

    fn settled(&self, run_id: &str) -> Result<DispatchEnd, Refusal> {
        Ok(DispatchEnd::Settled {
            run_id: run_id.to_owned(),
            session: self.session()?,
        })
    }

    /// Asks the worker the attempt in flight may have reached to stop, after the commit.
    fn stop_worker(&mut self) {
        let attempt = self.work.attempt().and_then(|d| {
            Some(Attempt {
                request: d.request,
                generation: d.generation,
                run_id: d.run_id.clone()?,
            })
        });
        if let Some(attempt) = attempt {
            self.emit(Effect::StopWorker { attempt });
        }
    }

    fn revoke_claim(&mut self) {
        if let Some(request) = self.work.attempt().map(|d| d.request) {
            self.emit(Effect::RevokeClaim { request });
        }
    }

    fn close_dispatch(&mut self, request: RequestId, end: DispatchEnd) {
        self.emit(Effect::CloseDispatch { request, end });
    }

    fn create_dispatch(&mut self, compose: Vec<TextSource>) -> RequestId {
        let request = RequestId {
            revision: self.work.request_revision,
            ordinal: self.work.next_ordinal,
        };
        if self.work.instruction_too_long {
            self.open(BlockKind::OwnerDecision, Some(BlockRef::InstructionTooLong));
        } else {
            self.emit(Effect::CreateDispatch { request, compose });
        }
        request
    }

    /// Queues a new instruction after an earlier one that was never sent.
    fn queue_new(&mut self, text: &str) {
        let mut compose = Vec::new();
        // A correction of text that no longer fits is the whole replacement.
        let replaces = self.work.awaits_replacement_text();
        if let Some(latest) = self.work.latest.filter(|l| !l.sent && !replaces) {
            compose.push(TextSource::Dispatch(latest.request));
        }
        compose.push(TextSource::New(text.to_owned()));
        if let Some(ready) = self.work.ready().map(|d| d.request) {
            self.close_dispatch(ready, DispatchEnd::Superseded);
        }
        self.create_dispatch(compose);
    }

    /// Ends the attempt in flight and queues what it carried, together with a waiting
    /// correction, as one instruction.
    fn requeue_attempt(&mut self, end: DispatchEnd) {
        let Some(attempt) = self.work.attempt().cloned() else {
            return;
        };
        let mut compose: Vec<TextSource> = attempt
            .earlier
            .iter()
            .copied()
            .chain([attempt.request])
            .map(TextSource::Dispatch)
            .collect();
        self.close_dispatch(attempt.request, end);
        if let Some(ready) = self.work.ready().map(|d| d.request) {
            compose.push(TextSource::Dispatch(ready));
            self.close_dispatch(ready, DispatchEnd::Superseded);
        }
        self.create_dispatch(compose);
    }

    /// The rules that hold after every commit.
    fn settle(&mut self, before: &Work, command: &Command) {
        let corrected = matches!(command, Command::Correct { .. });
        if self.work.phase == Phase::Queued {
            if self.work.is_observed() {
                self.emit(Effect::Unbind);
            }
            self.close_live_question();
            if self.work.ready().is_none() && !self.work.awaits_replacement_text() {
                match self.work.latest {
                    Some(latest) => {
                        self.create_dispatch(vec![TextSource::Dispatch(latest.request)]);
                    }
                    None => self.open(BlockKind::OwnerDecision, Some(BlockRef::NothingToSend)),
                }
            }
        }

        // A check that loses its window or last block is timed again.
        let held = |w: &Work| {
            w.blocks
                .iter()
                .any(|b| b.kind != BlockKind::CheckerUnavailable)
        };
        if before.phase == Phase::Checking
            && self.work.phase == Phase::Checking
            && !self.work.has_block(BlockKind::ObjectionWindow)
            && (before.has_block(BlockKind::ObjectionWindow) || held(before) && !held(&self.work))
        {
            let deadline = self.now.saturating_add(limits::CHECKING_DEADLINE_MS);
            self.emit(Effect::Deadline(Some(deadline)));
        }

        let state = self.work.run_state();
        if !corrected
            && state != before.run_state()
            && matches!(state, "paused" | "awaiting_owner" | "cancelled")
        {
            self.emit(Effect::Revision(self.work.revision + 1));
        }

        self.key_new_blocks();

        let lane = project_lane(&self.work, self.now);
        if lane != self.work.lane {
            self.emit(Effect::Lane(lane));
        }

        // Keys carry the revision the commit leaves behind.
        let told: Vec<(u64, BlockKind)> = self
            .work
            .blocks
            .iter()
            .filter(|b| b.id >= before.next_block_id && b.told_at_ms.is_some())
            .map(|b| (b.id, b.kind))
            .collect();
        for (id, kind) in told {
            self.notify(&id.to_string(), NoticeKind::Block(kind));
        }
        match self.work.phase {
            Phase::Done => self.notify("done", NoticeKind::Done),
            Phase::Cancelled => {
                if matches!(
                    command,
                    Command::Cancel {
                        cause: CancelCause::Owner,
                        ..
                    }
                ) {
                    self.notify("cancelled", NoticeKind::Cancelled);
                }
            }
            Phase::Queued | Phase::Sending | Phase::Running | Phase::Checking => {}
        }
    }

    fn notice_key(&self, what: &str) -> String {
        format!("{}:{}:{what}", self.work.goal_id, self.work.revision)
    }

    fn key_new_blocks(&mut self) {
        for index in 0..self.effects.len() {
            let Effect::OpenBlock(block) = &self.effects[index] else {
                continue;
            };
            if block.kind.releaser() != Releaser::Owner {
                continue;
            }
            let (id, key) = (block.id, self.notice_key(&block.id.to_string()));
            if let Effect::OpenBlock(block) = &mut self.effects[index] {
                block.notice_key = Some(key.clone());
            }
            if let Some(block) = self.work.blocks.iter_mut().find(|b| b.id == id) {
                block.notice_key = Some(key);
            }
        }
    }

    fn notify(&mut self, what: &str, kind: NoticeKind) {
        let key = self.notice_key(what);
        self.emit(Effect::Notice(Notice {
            key,
            kind,
            at_ms: self.now,
        }));
    }
}

fn is_live(state: DispatchState) -> bool {
    matches!(state, DispatchState::Claimed | DispatchState::Uncertain)
}
