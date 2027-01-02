//! What a command changes. A store writes each effect as it is, in order; nothing else
//! changes a [`Work`].

use crate::model::{
    Attempt, Binding, Block, BlockRef, CancelCause, Dispatch, DispatchEnd, DispatchState, Evidence,
    Lane, Latest, Notice, Phase, RequestId, Run, RunEnd, RunPhase, TextSource, Wait, Work,
};

/// A new state of an open dispatch, with what its row needs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DispatchMark {
    Started { run_id: String, session: String },
    Uncertain { code: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Effect {
    Phase(Phase),
    Revision(u64),
    /// A correction: new dispatch ordinals start over.
    RequestRevision(u64),
    AttemptRevision(u64),
    Generation(u64),
    Counters {
        refusals: u32,
        rework: u32,
        setup_retries: u32,
    },
    Deadline(Option<i64>),
    RetryNotBefore(Option<i64>),
    CreateDispatch {
        request: RequestId,
        compose: Vec<TextSource>,
    },
    ClaimDispatch {
        request: RequestId,
        run_id: String,
        generation: u64,
        earlier: Vec<RequestId>,
    },
    SetDispatch {
        request: RequestId,
        to: DispatchMark,
    },
    /// The run it was typed into succeeded; a next attempt no longer carries the earlier ones.
    ForgetEarlier {
        request: RequestId,
    },
    CloseDispatch {
        request: RequestId,
        end: DispatchEnd,
    },
    OpenRun {
        run_id: String,
        request: RequestId,
        harness_id: String,
        account_id: String,
        attempt: u32,
    },
    JoinRun {
        run_id: String,
        request: RequestId,
    },
    StartRun {
        run_id: String,
    },
    EndRun {
        run_id: String,
        end: RunEnd,
    },
    RecordUsage {
        request: RequestId,
        tokens: Option<u64>,
    },
    OpenWait(Wait),
    SettleWait {
        id: u64,
        failed: bool,
    },
    CancelWait {
        id: u64,
    },
    OpenBlock(Block),
    /// The display text of a block.
    Explain {
        id: u64,
        detail: String,
    },
    CloseBlock {
        id: u64,
    },
    /// The limit notice of a block that is not the owner's.
    BlockTold {
        id: u64,
        at_ms: i64,
    },
    BlockReminded {
        id: u64,
    },
    Bind(Binding),
    /// The owner's choice of pane, not yet sent anything.
    Chosen(Binding),
    Unbind,
    Evidence(Evidence),
    CancelCause(CancelCause),
    EverSent,
    Lane(Lane),
    Notice(Notice),
    Answer {
        request: RequestId,
        text: String,
    },
    StopWorker {
        attempt: Attempt,
    },
    RevokeClaim {
        request: RequestId,
    },
    CancelPart {
        goal_id: String,
    },
    /// The owner decision that held a plan as a whole is released in this part.
    ReleasePartHold {
        goal_id: String,
        reference: Option<BlockRef>,
    },
    /// This goal ended. The store issues `DependencyEnded` to every open goal with a pending
    /// wait on it, in the same transaction, except `except`, which is being cancelled itself.
    GoalEnded {
        failed: bool,
        except: Vec<String>,
    },
    RecordDelivery,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Change {
    pub effects: Vec<Effect>,
    /// The work after every effect.
    pub next: Work,
}

impl Work {
    pub fn apply(&mut self, effect: &Effect) {
        match effect {
            Effect::Phase(phase) => self.phase = *phase,
            Effect::Revision(revision) => self.revision = *revision,
            Effect::RequestRevision(revision) => {
                self.request_revision = *revision;
                self.next_ordinal = 1;
            }
            Effect::AttemptRevision(revision) => self.attempt_revision = *revision,
            Effect::Generation(generation) => self.generation = *generation,
            Effect::Counters {
                refusals,
                rework,
                setup_retries,
            } => {
                self.refusals = *refusals;
                self.rework = *rework;
                self.setup_retries = *setup_retries;
            }
            Effect::Deadline(at) => self.phase_deadline_ms = *at,
            Effect::RetryNotBefore(at) => self.retry_not_before_ms = *at,
            Effect::CreateDispatch { request, .. } => {
                self.dispatches.push(Dispatch {
                    request: *request,
                    state: DispatchState::Ready,
                    generation: self.generation,
                    run_id: None,
                    earlier: Vec::new(),
                });
                self.latest = Some(Latest {
                    request: *request,
                    sent: false,
                });
                self.next_ordinal = request.ordinal + 1;
                // A choice nothing was sent to yet follows the instruction waiting for it.
                if !self.ever_sent {
                    if let Some(binding) = self.binding.as_mut().filter(|b| !b.observed) {
                        binding.request = *request;
                    }
                }
            }
            Effect::ClaimDispatch {
                request,
                run_id,
                generation,
                earlier,
            } => {
                if let Some(d) = self.dispatch_mut(*request) {
                    d.state = DispatchState::Claimed;
                    d.run_id = Some(run_id.clone());
                    d.generation = *generation;
                    d.earlier.clone_from(earlier);
                }
                self.mark_sent(*request, true);
            }
            Effect::SetDispatch { request, to } => {
                if let Some(d) = self.dispatch_mut(*request) {
                    d.state = match to {
                        DispatchMark::Started { .. } => DispatchState::Started,
                        DispatchMark::Uncertain { .. } => DispatchState::Uncertain,
                    };
                }
            }
            Effect::ForgetEarlier { request } => {
                if let Some(d) = self.dispatch_mut(*request) {
                    d.earlier.clear();
                }
            }
            Effect::CloseDispatch { request, end } => {
                self.dispatches.retain(|d| d.request != *request);
                if *end == DispatchEnd::Released {
                    self.mark_sent(*request, false);
                }
            }
            Effect::OpenRun {
                run_id,
                request,
                attempt,
                ..
            } => {
                self.run_attempts = *attempt;
                self.run = Some(Run {
                    run_id: run_id.clone(),
                    state: RunPhase::Queued,
                    requests: vec![*request],
                });
            }
            Effect::JoinRun { run_id, request } => {
                if let Some(run) = self.run.as_mut().filter(|r| r.run_id == *run_id) {
                    run.requests.push(*request);
                }
            }
            Effect::StartRun { run_id } => {
                if let Some(run) = self.run.as_mut().filter(|r| r.run_id == *run_id) {
                    run.state = RunPhase::Running;
                }
            }
            Effect::EndRun { run_id, .. } => {
                if self.run.as_ref().is_some_and(|r| r.run_id == *run_id) {
                    self.run = None;
                }
            }
            Effect::OpenWait(wait) => {
                self.next_wait_id = wait.id + 1;
                self.waits.push(wait.clone());
            }
            Effect::SettleWait { id, .. } | Effect::CancelWait { id } => {
                self.waits.retain(|w| w.id != *id);
            }
            Effect::OpenBlock(block) => {
                self.next_block_id = block.id + 1;
                self.blocks.push(block.clone());
            }
            Effect::CloseBlock { id } => self.blocks.retain(|b| b.id != *id),
            Effect::BlockTold { id, at_ms } => {
                if let Some(b) = self.blocks.iter_mut().find(|b| b.id == *id) {
                    b.told_at_ms = Some(*at_ms);
                }
            }
            Effect::BlockReminded { id } => {
                if let Some(b) = self.blocks.iter_mut().find(|b| b.id == *id) {
                    b.reminded = true;
                }
            }
            Effect::Bind(binding) | Effect::Chosen(binding) => self.binding = Some(binding.clone()),
            Effect::Unbind => self.binding = None,
            Effect::Evidence(evidence) => self.evidence = Some(evidence.clone()),
            Effect::EverSent => self.ever_sent = true,
            Effect::Lane(lane) => self.lane = lane.clone(),
            Effect::CancelPart { goal_id } => self.parts.retain(|p| p != goal_id),
            Effect::RecordUsage { .. }
            | Effect::Notice(_)
            | Effect::Answer { .. }
            | Effect::StopWorker { .. }
            | Effect::RevokeClaim { .. }
            | Effect::ReleasePartHold { .. }
            | Effect::GoalEnded { .. }
            | Effect::RecordDelivery
            | Effect::CancelCause(_)
            | Effect::Explain { .. } => {}
        }
    }

    fn dispatch_mut(&mut self, request: RequestId) -> Option<&mut Dispatch> {
        self.dispatches.iter_mut().find(|d| d.request == request)
    }

    fn mark_sent(&mut self, request: RequestId, sent: bool) {
        if let Some(latest) = self.latest.as_mut().filter(|l| l.request == request) {
            latest.sent = sent;
        }
    }
}
