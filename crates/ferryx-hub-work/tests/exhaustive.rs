//! Every reachable state of `decide`, the rules that hold after every commit, the shape a store
//! needs of every effect list, and proof that the rules catch eight seeded defects.
//!
//! `decide` is pure and each command is one commit, so a crash between commits is just some other
//! command arriving next; every command is issued in every state. Six bounded runs keep the
//! space finite: `flow` (two corrections, the send and check path), `corrected` (one correction
//! with the blocks a correction treats in its own way), two `holds` runs (every block kind, one at
//! a time beside those the flow opens), `plans` (a plan and its part) and `timers` (every limit and
//! reminder).
//!
//! The state key holds no revision, generation, id or time, only how they relate.

use std::collections::{BTreeSet, HashMap};
use std::time::Instant;

use ferryx_hub_work::limits::REMINDER_DELAY_MS;
use ferryx_hub_work::{
    decide, project_lane_status, Attempt, Block, BlockKind, BlockRef, Change, Command, Dependency,
    DependencyState, DispatchEnd, DispatchMark, DispatchState, Effect, LaneStatus, NotSentReason,
    NoticeKind, Phase, Refusal, Releaser, RequestId, RunFailure, RunOutcome, RunRowState,
    SendResolution, TextSource, WaitRequest, Work,
};

const NOW: i64 = 1_000_000_000_000;
const CHOSEN: &str = "pane-chosen";

/// Text bits: what a worker has to hear before a result counts.
const ADMITTED: u8 = 1;
const FIX: u8 = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Defect {
    None,
    SplitRunEnd,
    SilentFence,
    NoticeAfterCommit,
    AutoResend,
    NoEscalation,
    StaleCheck,
    SteerThenCommit,
    NoRequeue,
}

/// The work plus what a store and a worker would know about it.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct Sim {
    work: Work,
    /// The text bits each dispatch that may still be composed from carries.
    texts: Vec<(RequestId, u8)>,
    /// Open dispatches that were handed to a worker for typing.
    typed: Vec<RequestId>,
    delivered: u8,
    required: u8,
    corrections: u8,
    /// Text bits typed into the run that has not succeeded; a re-queued instruction has them all.
    given: u8,
    /// Runs a worker of the hub's own may still be working on and was not told to stop.
    live: Vec<String>,
    /// The pane the owner chose has had nothing delivered yet, so a delivery may name it.
    chosen: bool,
}

impl Sim {
    fn text(&self, request: RequestId) -> u8 {
        self.texts
            .iter()
            .find(|(r, _)| *r == request)
            .map_or(0, |(_, bits)| *bits)
    }
}

#[derive(Debug, Clone)]
enum Action {
    Do(Command),
    /// Time passes until this block's limit, retry or window is due.
    Due(u64),
    /// A day passes since the owner was told about this block.
    Day(u64),
    /// Time passes until a refused send may be tried again.
    Backoff,
}

struct Scope {
    name: &'static str,
    corrections: u8,
    opens: Vec<(BlockKind, Option<BlockRef>)>,
    max_open: usize,
    waits: Vec<Vec<WaitRequest>>,
    reminders: bool,
    liveness: bool,
    inits: Vec<(&'static str, Sim)>,
}

fn child() -> Dependency {
    Dependency::Child("k".to_owned())
}

fn event() -> Dependency {
    Dependency::Event("e".to_owned())
}

fn init(work: Work, observed: bool, blocks: Vec<(BlockKind, Option<BlockRef>)>) -> Sim {
    let command = Command::Admit {
        chosen: None,
        instruction: "a".to_owned(),
        observed: observed.then(|| "pane".to_owned()),
        blocks,
    };
    let empty = Sim {
        work,
        texts: Vec::new(),
        typed: Vec::new(),
        delivered: 0,
        required: ADMITTED,
        corrections: 0,
        given: 0,
        live: Vec::new(),
        chosen: false,
    };
    let change = decide(&empty.work, &command, NOW).expect("admit");
    let mut sim = follow(&empty, &command, &change);
    if observed {
        // The owner's session already has its instruction.
        sim.delivered = ADMITTED;
    }
    sim
}

/// Work the owner chose a pane for, with nothing sent to it yet.
fn chosen_pane() -> Sim {
    let command = Command::Admit {
        chosen: Some(CHOSEN.to_owned()),
        instruction: "a".to_owned(),
        observed: None,
        blocks: Vec::new(),
    };
    let mut empty = init(new_work(), false, Vec::new());
    empty.work = new_work();
    empty.texts.clear();
    let change = decide(&empty.work, &command, NOW).expect("admit");
    let mut sim = follow(&empty, &command, &change);
    sim.chosen = true;
    sim
}

/// The flow from a pane the owner chose: a session is only called delivered while it is the
/// one the run reported, or the chosen one before anything else was delivered.
fn chosen_scope() -> Scope {
    let [flow, ..] = scopes();
    Scope {
        name: "chosen pane",
        corrections: 1,
        inits: vec![("admit chosen", chosen_pane())],
        ..flow
    }
}

fn new_work() -> Work {
    let mut work = Work::new("g");
    work.max_send_refusals = 1;
    work.max_rework = 1;
    work
}

/// A converted goal that has no instruction at all.
fn converted() -> Sim {
    let mut work = new_work();
    work.revision = 2;
    work.request_revision = 1;
    let reference = Some(BlockRef::NothingToSend);
    let command = Command::OpenBlock {
        kind: BlockKind::OwnerDecision,
        reference,
        detail: None,
    };
    let empty = Sim {
        work,
        texts: Vec::new(),
        typed: Vec::new(),
        delivered: 0,
        required: 0,
        corrections: 0,
        given: 0,
        live: Vec::new(),
        chosen: false,
    };
    let change = decide(&empty.work, &command, NOW).expect("open");
    follow(&empty, &command, &change)
}

fn all_opens() -> Vec<(BlockKind, Option<BlockRef>)> {
    vec![
        (BlockKind::CeilingPause, None),
        (BlockKind::OwnerDecision, Some(BlockRef::RemoteHostUnmapped)),
        (BlockKind::LimitReached, None),
        (BlockKind::GrantMissing, None),
        (BlockKind::RunFailed, None),
        (BlockKind::SetupMissing, None),
        (BlockKind::HostUnreachable, None),
        (BlockKind::Capacity, None),
        (BlockKind::CheckerUnavailable, None),
        (BlockKind::ChildGoal, Some(BlockRef::Dependency(child()))),
        (
            BlockKind::ExternalEvent,
            Some(BlockRef::Dependency(event())),
        ),
    ]
}

fn pending(dependency: Dependency) -> WaitRequest {
    WaitRequest::Dependency(dependency, DependencyState::Pending)
}

fn ended(state: DependencyState) -> WaitRequest {
    WaitRequest::Dependency(child(), state)
}

/// Every block kind opened from outside, in two halves that run side by side.
fn holds(name: &'static str, by_owner: bool) -> Scope {
    Scope {
        name,
        corrections: 0,
        opens: all_opens()
            .into_iter()
            .filter(|(kind, _)| (kind.releaser() == Releaser::Owner) == by_owner)
            .collect(),
        max_open: 1,
        waits: vec![
            Vec::new(),
            vec![WaitRequest::WorkerBlocked],
            vec![pending(child()), pending(child())],
            vec![ended(DependencyState::Finished)],
            vec![ended(DependencyState::Failed)],
            vec![pending(event()), WaitRequest::WorkerBlocked],
        ],
        reminders: false,
        liveness: true,
        inits: vec![("admit", init(new_work(), false, Vec::new()))],
    }
}

fn scopes() -> [Scope; 6] {
    let mut part = new_work();
    part.parent = Some("plan".to_owned());
    let mut plan = new_work();
    plan.parts = vec!["part".to_owned()];
    let code = vec![(
        BlockKind::OwnerDecision,
        Some(BlockRef::Code("BUDGET".to_owned())),
    )];
    [
        Scope {
            name: "flow",
            corrections: 2,
            opens: Vec::new(),
            max_open: 0,
            waits: vec![
                Vec::new(),
                vec![WaitRequest::WorkerBlocked],
                vec![pending(child())],
            ],
            reminders: false,
            liveness: true,
            inits: vec![
                ("admit", init(new_work(), false, Vec::new())),
                ("admit observed", init(new_work(), true, Vec::new())),
            ],
        },
        // The blocks a correction treats in its own way, and the converted goal only one fills.
        Scope {
            name: "corrected",
            corrections: 1,
            opens: vec![
                (BlockKind::CheckerUnavailable, None),
                (BlockKind::Capacity, None),
                (BlockKind::HostUnreachable, None),
                (BlockKind::OwnerDecision, Some(BlockRef::RemoteHostUnmapped)),
            ],
            max_open: 1,
            waits: vec![
                Vec::new(),
                vec![WaitRequest::WorkerBlocked],
                vec![pending(event())],
            ],
            reminders: false,
            liveness: true,
            inits: vec![
                ("admit", init(new_work(), false, Vec::new())),
                ("converted", converted()),
            ],
        },
        holds("holds by owner", true),
        holds("holds by others", false),
        // A plan and its part differ in what their commands reach outside the goal.
        Scope {
            name: "plans",
            corrections: 0,
            opens: Vec::new(),
            max_open: 0,
            waits: vec![Vec::new(), vec![ended(DependencyState::Failed)]],
            reminders: false,
            liveness: true,
            inits: vec![
                ("admit part", init(part, false, Vec::new())),
                ("admit held plan", init(plan, false, code)),
            ],
        },
        Scope {
            name: "timers",
            corrections: 0,
            opens: all_opens()
                .into_iter()
                .filter(|(kind, _)| {
                    kind.releaser() != Releaser::Owner || *kind == BlockKind::SetupMissing
                })
                .collect(),
            max_open: 1,
            waits: vec![Vec::new()],
            reminders: true,
            liveness: true,
            inits: vec![("admit", init(new_work(), false, Vec::new()))],
        },
    ]
}

/// What a store and a worker learn from an accepted command.
fn follow(sim: &Sim, command: &Command, change: &Change) -> Sim {
    let mut next = sim.clone();
    next.work = change.next.clone();
    match command {
        Command::Correct { .. } => {
            next.corrections = next.corrections.saturating_add(1).min(2);
            let bit = 1 << next.corrections;
            next.required |= bit;
            next.delivered &= !bit;
        }
        Command::CheckFailed { .. } => {
            next.required |= FIX;
            next.delivered &= !FIX;
        }
        _ => {}
    }
    if let (Command::Steer { .. }, Some(ready)) = (command, sim.work.ready()) {
        if !next.typed.contains(&ready.request) {
            next.typed.push(ready.request);
        }
    }
    match command {
        // Typed, or possibly typed.
        Command::Started { attempt, .. } | Command::SendUnknown { attempt, .. } => {
            if !next.live.contains(&attempt.run_id) {
                next.live.push(attempt.run_id.clone());
            }
        }
        Command::NotSent { attempt, .. } | Command::SteerRefused { attempt } => {
            next.live.retain(|r| *r != attempt.run_id);
        }
        Command::RunEnded {
            attempt, outcome, ..
        } => match outcome {
            RunOutcome::Unknown { .. } => {}
            RunOutcome::Ok { .. } => {
                next.given = 0;
                next.live.retain(|r| *r != attempt.run_id);
            }
            RunOutcome::Failed { .. } | RunOutcome::Interrupted { .. } => {
                next.live.retain(|r| *r != attempt.run_id);
            }
        },
        _ => {}
    }
    for effect in &change.effects {
        match effect {
            Effect::OpenRun { .. } => next.given = 0,
            Effect::StopWorker { attempt } => next.live.retain(|r| *r != attempt.run_id),
            Effect::CreateDispatch { request, compose } => {
                let bits = compose.iter().fold(0, |bits, source| {
                    bits | match source {
                        TextSource::Dispatch(earlier) => next.text(*earlier),
                        TextSource::New(text) => match text.as_str() {
                            "a" => ADMITTED,
                            "c1" => 2,
                            "c2" => 4,
                            _ => FIX,
                        },
                    }
                });
                next.texts.retain(|(r, _)| r != request);
                next.texts.push((*request, bits));
            }
            Effect::ClaimDispatch { request, .. } => {
                if !next.typed.contains(request) {
                    next.typed.push(*request);
                }
            }
            Effect::SetDispatch {
                request,
                to: DispatchMark::Started { session, .. },
            } => {
                next.delivered |= next.text(*request);
                next.chosen &= session == CHOSEN;
            }
            Effect::CloseDispatch {
                request,
                end: DispatchEnd::Settled { run_id, session },
            } => {
                next.delivered |= next.text(*request);
                next.chosen &= session == CHOSEN;
                // The owner confirmed it: the run is graded as it is.
                if matches!(command, Command::ResolveSend { .. }) {
                    next.given = 0;
                    // A chosen pane carries no run in its name, so the run does.
                    next.live.retain(|r| {
                        format!("s-{r}") != *session && !(session == CHOSEN && r == run_id)
                    });
                }
            }
            _ => {}
        }
    }
    // What a run was given is known once its claims carry their text.
    for effect in &change.effects {
        if let Effect::ClaimDispatch { request, .. } = effect {
            next.given |= next.text(*request);
        }
    }
    let work = &next.work;
    let open: Vec<RequestId> = work.dispatches.iter().map(|d| d.request).collect();
    next.typed.retain(|r| open.contains(r));
    next.texts.retain(|(r, _)| {
        open.contains(r)
            || work.latest.is_some_and(|l| l.request == *r)
            || work.dispatches.iter().any(|d| d.earlier.contains(r))
    });
    next
}

fn issue(sim: &Sim, command: &Command, defect: Defect) -> Result<Change, Refusal> {
    if defect == Defect::NoEscalation && matches!(command, Command::Overdue { .. }) {
        return Err(Refusal::InvalidCommand("seeded: no escalation"));
    }
    let mut change = decide(&sim.work, command, NOW)?;
    match (defect, command) {
        // The run is ended in one commit and the goal moved in another.
        (
            Defect::SplitRunEnd,
            Command::RunEnded {
                outcome: RunOutcome::Ok { .. },
                ..
            },
        ) => change
            .effects
            .retain(|e| matches!(e, Effect::EndRun { .. })),
        // A stale fence pauses without telling anyone.
        (
            Defect::SilentFence,
            Command::NotSent {
                reason: NotSentReason::LeaseLost,
                ..
            },
        ) => change.effects.push(Effect::OpenBlock(Block {
            id: change.next.next_block_id,
            kind: BlockKind::CeilingPause,
            reference: None,
            opened_at_ms: NOW,
            escalate_at_ms: None,
            told_at_ms: None,
            reminded: false,
            notice_key: None,
        })),
        (Defect::NoticeAfterCommit, Command::RunEnded { .. }) => {
            change.effects.retain(|e| !matches!(e, Effect::Notice(_)));
            for effect in &mut change.effects {
                if let Effect::OpenBlock(block) = effect {
                    block.told_at_ms = None;
                }
            }
        }
        (Defect::AutoResend, Command::SendUnknown { attempt, .. }) => {
            change.effects = vec![Effect::ClaimDispatch {
                request: attempt.request,
                run_id: attempt.run_id.clone(),
                generation: attempt.generation,
                earlier: Vec::new(),
            }];
        }
        (Defect::StaleCheck, Command::Correct { .. }) if sim.work.phase == Phase::Checking => {
            change
                .effects
                .retain(|e| !matches!(e, Effect::Phase(_) | Effect::Deadline(_)));
        }
        // Typed before anything records it.
        (Defect::SteerThenCommit, Command::Steer { .. }) => change.effects.clear(),
        (Defect::NoRequeue, Command::NotSent { .. }) => change
            .effects
            .retain(|e| !matches!(e, Effect::CreateDispatch { .. })),
        _ => return Ok(change),
    }
    change.next = sim.work.clone();
    for effect in &change.effects {
        change.next.apply(effect);
    }
    Ok(change)
}

fn told(block: &Block) -> bool {
    // His own pause is answered by the command that asked for it.
    block.kind == BlockKind::OwnerPause || block.told_at_ms.is_some()
}

/// The rules that hold after every commit.
fn broken(sim: &Sim) -> Option<&'static str> {
    let w = &sim.work;
    if w.run.is_some() && !matches!(w.phase, Phase::Sending | Phase::Running) {
        return Some("a run is open where its end cannot be recorded");
    }
    let uncertain = w
        .dispatches
        .iter()
        .any(|d| d.state == DispatchState::Uncertain);
    let unknown = w.has_block(BlockKind::UnknownSend);
    for b in &w.blocks {
        if b.kind.releaser() == Releaser::Owner {
            if !told(b) {
                return Some("an owner block has no notice");
            }
        } else if b.escalate_at_ms.is_none() {
            return Some("a block has neither a notice nor a limit");
        }
        if matches!(b.reference, Some(BlockRef::Request(_))) && w.run.is_none() {
            return Some("a live question outlived its run");
        }
        if let Some(BlockRef::Dependency(d)) = &b.reference {
            if !w.waits.iter().any(|wait| wait.dependency == *d) {
                return Some("a dependency block has no wait");
            }
        }
    }
    if w.phase.is_final() {
        if !w.blocks.is_empty() {
            return Some("finished work has an open block");
        }
        if !w.dispatches.is_empty() || w.run.is_some() || !w.waits.is_empty() {
            return Some("finished work has an open dispatch, run or wait");
        }
    }
    let ready: Vec<_> = w
        .dispatches
        .iter()
        .filter(|d| d.state == DispatchState::Ready)
        .collect();
    if ready.len() > 1
        || ready
            .iter()
            .any(|d| d.request.revision != w.request_revision)
    {
        return Some("more than one ready dispatch, or a stale one");
    }
    let nothing = w
        .blocks
        .iter()
        .any(|b| b.reference == Some(BlockRef::NothingToSend));
    if w.phase == Phase::Queued && ready.len() != usize::from(!nothing) {
        return Some("queued work without exactly one ready dispatch");
    }
    if w.dispatches.len() - ready.len() > 1 {
        return Some("two attempts in flight");
    }
    if uncertain != unknown {
        return Some("an uncertain dispatch and unknown_send disagree");
    }
    if w.phase == Phase::Checking {
        if w.attempt_revision != w.request_revision {
            return Some("checking has an old attempt");
        }
        if w.attempt().is_some() && !unknown {
            return Some("checking while an attempt is in flight");
        }
    }
    if !w.phase.is_final() {
        let held = w
            .dispatches
            .iter()
            .fold(sim.delivered, |bits, d| bits | sim.text(d.request));
        if sim.required & !held != 0 {
            return Some("a correction was dropped");
        }
    }
    if matches!(w.phase, Phase::Checking | Phase::Done)
        && !unknown
        && sim.required & !sim.delivered != 0
    {
        return Some("a result is checked while a correction is undelivered");
    }
    if w.phase == Phase::Done
        && w.evidence.as_ref().map(|e| e.request_revision) != Some(w.request_revision)
    {
        return Some("done without evidence for the current request");
    }
    let window = w.has_block(BlockKind::ObjectionWindow);
    if window && w.has_block(BlockKind::CheckerUnavailable) {
        return Some("the checker is unavailable after its check passed");
    }
    // Inside the objection window the window itself is the clock.
    let timed = matches!(w.phase, Phase::Sending | Phase::Running)
        || (w.phase == Phase::Checking && !window);
    if timed != w.phase_deadline_ms.is_some() {
        return Some("a phase deadline is missing or left over");
    }
    if w.phase == Phase::Sending && (w.run.is_none() || w.attempt().is_none()) {
        return Some("sending without a claim");
    }
    if w.phase == Phase::Running
        && !w.is_observed()
        && !(w.run.is_some() && w.attempt().is_some())
        && w.blocks.is_empty()
    {
        return Some("running with no live attempt and no block");
    }
    if w.phase == Phase::Queued && w.is_observed() {
        return Some("queued work still bound to the owner's session");
    }
    let current = w.attempt().and_then(|d| d.run_id.as_ref());
    if sim.live.iter().any(|run| Some(run) != current) {
        return Some("a worker of an old attempt was never told to stop");
    }
    if w.has_pause() && !sim.live.is_empty() {
        return Some("a pause leaves a live worker working");
    }
    if w.lane.status != project_lane_status(w.phase, &w.blocks, w.ever_sent) {
        return Some("the lane does not show the work");
    }
    None
}

/// The effects executed one by one against the constraints of the store's tables.
fn misshapen(before: &Work, change: &Change) -> Option<&'static str> {
    let mut w = before.clone();
    let mut ended = 0;
    for effect in &change.effects {
        match effect {
            Effect::OpenBlock(b) => {
                if b.kind.releaser() == Releaser::Owner && b.notice_key.is_none() {
                    return Some("an owner block is written without its notice key");
                }
                if b.notice_key.is_none() && b.escalate_at_ms.is_none() {
                    return Some("a block row has neither a key nor a limit");
                }
                if w.blocks
                    .iter()
                    .any(|x| x.kind == b.kind && x.reference == b.reference)
                {
                    return Some("the same block is open twice");
                }
            }
            Effect::Notice(n) if matches!(n.kind, NoticeKind::Block(_)) => {
                let keyed = change.effects.iter().any(
                    |e| matches!(e, Effect::OpenBlock(b) if b.notice_key.as_ref() == Some(&n.key)),
                );
                if !keyed {
                    return Some("a block notice does not use its block's key");
                }
                if n.kind == NoticeKind::Block(BlockKind::OwnerPause) {
                    return Some("his own pause is announced to him");
                }
            }
            Effect::CreateDispatch { .. } if w.ready().is_some() => {
                return Some("two ready rows");
            }
            Effect::SetDispatch {
                request,
                to: DispatchMark::Started { run_id, session },
            } => {
                if w.binding.as_ref().map(|b| &b.session) != Some(session) {
                    return Some("a dispatch is started before its session is bound");
                }
                if !w
                    .dispatches
                    .iter()
                    .any(|d| d.request == *request && d.run_id.as_ref() == Some(run_id))
                {
                    return Some("a dispatch is started on another run");
                }
            }
            Effect::SetDispatch {
                to: DispatchMark::Uncertain { code },
                ..
            } if code.is_empty() => return Some("an uncertain row has no code"),
            Effect::CloseDispatch {
                end: DispatchEnd::Settled { run_id, session },
                ..
            } if run_id.is_empty() || (*session != format!("s-{run_id}") && session != CHOSEN) => {
                return Some("a run is settled without its own session");
            }
            Effect::OpenRun {
                harness_id,
                attempt,
                ..
            } if harness_id.is_empty() || *attempt != w.run_attempts + 1 => {
                return Some("a run row has no harness or a repeated attempt");
            }
            Effect::EndRun { end, .. } => {
                let (state, failure) = end.row();
                if (state == RunRowState::Succeeded) == failure.is_some() {
                    return Some("a run row's failure does not match its state");
                }
            }
            Effect::Lane(lane) => {
                if (lane.status == LaneStatus::DoneClaimed) != lane.claim.is_some()
                    || (lane.status == LaneStatus::VerifiedDone) != lane.close.is_some()
                {
                    return Some("the lane lacks its claim or close columns");
                }
            }
            Effect::GoalEnded { .. } => ended += 1,
            _ => {}
        }
        w.apply(effect);
    }
    if ended != usize::from(change.next.phase.is_final() && !before.phase.is_final()) {
        return Some("waiting goals do not hear that this one ended");
    }
    None
}

/// The rules that need both ends of a commit.
fn broken_step(
    before: &Sim,
    command: &Command,
    change: &Change,
    after: &Sim,
) -> Option<&'static str> {
    let (a, b) = (&before.work, &after.work);
    let mut replayed = a.clone();
    for effect in &change.effects {
        replayed.apply(effect);
    }
    if replayed != change.next {
        return Some("the effects do not give the next state");
    }
    if let Some(why) = misshapen(a, change) {
        return Some(why);
    }
    let names_chosen = change.effects.iter().any(|e| {
        matches!(
            e,
            Effect::SetDispatch {
                to: DispatchMark::Started { session, .. },
                ..
            } | Effect::CloseDispatch {
                end: DispatchEnd::Settled { session, .. },
                ..
            } if session == CHOSEN
        )
    });
    if names_chosen && !before.chosen {
        return Some("a stale session is called delivered");
    }
    if a.phase.is_final() {
        return Some("finished work took a command");
    }
    if a.phase != b.phase
        && matches!(
            command,
            Command::OpenBlock { .. }
                | Command::CloseBlock { .. }
                | Command::Pause { .. }
                | Command::Resume { .. }
                | Command::Overdue { .. }
                | Command::Asked { .. }
                | Command::Answer { .. }
                | Command::Approve { .. }
                | Command::ReleasePartHold { .. }
        )
    {
        return Some("a block changed the phase");
    }
    if a.request_revision != b.request_revision && !matches!(command, Command::Correct { .. }) {
        return Some("the request text is renamed without a correction");
    }
    let may_stop = matches!(
        command,
        Command::Pause { .. }
            | Command::OpenBlock {
                kind: BlockKind::CeilingPause,
                ..
            }
            | Command::Started { .. }
            | Command::SendUnknown { .. }
            | Command::ResolveSend {
                resolution: SendResolution::Resend,
                ..
            }
            | Command::Cancel { .. }
    );
    let stops = change
        .effects
        .iter()
        .any(|e| matches!(e, Effect::StopWorker { .. }));
    if stops && (!may_stop || a.is_observed()) {
        return Some("a worker is stopped that has to be left alone");
    }
    let requeues = matches!(
        command,
        Command::NotSent { .. }
            | Command::SteerRefused { .. }
            | Command::RunEnded {
                outcome: RunOutcome::Failed { .. } | RunOutcome::Interrupted { .. },
                ..
            }
            | Command::ResolveSend {
                resolution: SendResolution::Resend,
                ..
            }
    );
    if requeues {
        let next = b.ready().map_or(0, |d| after.text(d.request));
        if before.given & !next != 0 {
            return Some("part of what the stopped run was given is not sent again");
        }
    }
    if b.phase == Phase::Done {
        match command {
            Command::Finish { .. } => {
                if !a
                    .blocks
                    .iter()
                    .any(|w| w.escalate_at_ms.is_some_and(|due| due <= NOW))
                {
                    return Some("done before the objection window was due");
                }
            }
            Command::CheckPassed { .. } => {}
            _ => return Some("done without a check"),
        }
    }
    for effect in &change.effects {
        if let Effect::ClaimDispatch { request, .. } = effect {
            if before.typed.contains(request) {
                return Some("a request id was typed twice");
            }
        }
    }
    if let (Command::Steer { .. }, Some(ready)) = (command, a.ready()) {
        if before.typed.contains(&ready.request) {
            return Some("a request id was typed twice");
        }
    }
    if let Some(claimed) = a.attempt().filter(|d| d.state == DispatchState::Claimed) {
        let still = b
            .dispatches
            .iter()
            .any(|d| d.request == claimed.request && d.state == DispatchState::Claimed);
        let answered = matches!(
            command,
            Command::NotSent { .. }
                | Command::Started { .. }
                | Command::SendUnknown { .. }
                | Command::Steered { .. }
                | Command::SteerUnknown { .. }
                | Command::SteerRefused { .. }
                | Command::RunEnded { .. }
                | Command::ResolveSend { .. }
                | Command::Cancel { .. }
        );
        if !still && !answered {
            return Some("a claimed send was replaced before anything answered it");
        }
    }
    let holds = |w: &Work| matches!(w.run_state(), "paused" | "awaiting_owner" | "cancelled");
    let moved =
        matches!(command, Command::Correct { .. }) || (holds(b) && a.run_state() != b.run_state());
    if b.revision != a.revision + u64::from(moved) {
        return Some("revision moved where it does not move today");
    }
    // Block ids only grow and each block is told late and reminded once, so keys never repeat.
    for effect in &change.effects {
        let Effect::Notice(notice) = effect else {
            continue;
        };
        let block = |suffix: &str| {
            notice
                .key
                .strip_suffix(suffix)
                .and_then(|k| k.rsplit(':').next())
                .and_then(|id| id.parse::<u64>().ok())
        };
        let fresh = match notice.kind {
            NoticeKind::Block(_) => block("").is_some_and(|id| id >= a.next_block_id),
            NoticeKind::Late(_) => a
                .blocks
                .iter()
                .any(|x| Some(x.id) == block(":late") && x.told_at_ms.is_none()),
            NoticeKind::Reminder(_) => a
                .blocks
                .iter()
                .any(|x| Some(x.id) == block(":reminder") && !x.reminded),
            NoticeKind::Done | NoticeKind::Cancelled => !a.phase.is_final(),
        };
        if !fresh {
            return Some("a notice key repeats");
        }
    }
    None
}

fn failure() -> RunFailure {
    RunFailure {
        code: "HOST_CODE".to_owned(),
        text: "host text".to_owned(),
    }
}

fn key(sim: &Sim) -> Sim {
    let mut k = sim.clone();
    let w = &mut k.work;
    w.dispatches
        .sort_by_key(|d| (d.state, d.earlier.len(), d.request));
    let current_run = w
        .run
        .as_ref()
        .map(|r| r.run_id.clone())
        .or_else(|| w.attempt().and_then(|d| d.run_id.clone()));
    let mut names: Vec<RequestId> = w.dispatches.iter().map(|d| d.request).collect();
    let open = names.len();
    let closed = w
        .dispatches
        .iter()
        .flat_map(|d| d.earlier.iter().copied())
        .chain(w.latest.map(|l| l.request))
        .chain(w.binding.as_ref().map(|b| b.request));
    for request in closed.collect::<Vec<_>>() {
        if !names.contains(&request) {
            names.push(request);
        }
    }
    let name = |request: RequestId| {
        names.iter().position(|n| *n == request).map_or(
            RequestId {
                revision: 9,
                ordinal: 0,
            },
            |i| RequestId {
                revision: u64::from(i >= open),
                ordinal: u32::try_from(i).expect("few"),
            },
        )
    };
    for d in &mut w.dispatches {
        d.request = name(d.request);
        for earlier in &mut d.earlier {
            *earlier = name(*earlier);
        }
        d.generation = 0;
        d.run_id = None;
    }
    if let Some(latest) = &mut w.latest {
        latest.request = name(latest.request);
    }
    if let Some(binding) = &mut w.binding {
        binding.request = name(binding.request);
        // Which run reported the session matters, not its name.
        if !binding.observed {
            if binding.session != CHOSEN {
                let own = current_run.is_none_or(|run| binding.session == format!("s-{run}"));
                binding.session = if own { "own" } else { "old" }.to_owned();
            }
        }
    }
    if let Some(run) = &mut w.run {
        run.run_id.clear();
        run.requests.clear();
    }
    let due = |at: i64| i64::from(at > NOW);
    for b in &mut w.blocks {
        b.id = 0;
        b.opened_at_ms = 0;
        b.escalate_at_ms = b.escalate_at_ms.map(due);
        b.told_at_ms = b
            .told_at_ms
            .map(|t| due(t.saturating_add(REMINDER_DELAY_MS)));
        b.notice_key = None;
        if let Some(BlockRef::Request(request)) = b.reference {
            b.reference = Some(BlockRef::Request(name(request)));
        }
    }
    w.blocks
        .sort_by(|x, y| (x.kind, &x.reference).cmp(&(y.kind, &y.reference)));
    for wait in &mut w.waits {
        wait.id = 0;
    }
    w.waits.sort_by(|x, y| x.dependency.cmp(&y.dependency));
    w.waits.dedup();
    w.revision = 0;
    w.attempt_revision = u64::from(w.attempt_revision == w.request_revision);
    if let Some(evidence) = &mut w.evidence {
        evidence.request_revision = u64::from(evidence.request_revision == w.request_revision);
        evidence.id.clear();
    }
    w.request_revision = 1;
    w.generation = 0;
    w.phase_deadline_ms = w.phase_deadline_ms.map(|_| 0);
    w.retry_not_before_ms = w.retry_not_before_ms.map(due);
    w.next_block_id = 0;
    w.next_wait_id = 0;
    w.next_ordinal = 0;
    w.run_attempts = 0;
    if let Some(claim) = &mut w.lane.claim {
        claim.evidence_id.clear();
        claim.claimed_at_ms = 0;
        claim.objection_until_ms = 0;
    }
    if let Some(close) = &mut w.lane.close {
        close.evidence_id.clear();
        close.close_at_ms = 0;
    }
    // Every live run is the current attempt's, or a rule is already broken.
    k.live.truncate(1);
    for run in &mut k.live {
        run.clear();
    }
    for (request, _) in &mut k.texts {
        *request = name(*request);
    }
    k.texts.sort_unstable();
    for request in &mut k.typed {
        *request = name(*request);
    }
    k.typed.sort_unstable();
    k
}

/// The send results, for one way of naming a send.
fn send_results(attempt: &Attempt) -> [Command; 9] {
    let attempt = || attempt.clone();
    [
        Command::NotSent {
            attempt: attempt(),
            reason: NotSentReason::Refused,
        },
        Command::NotSent {
            attempt: attempt(),
            reason: NotSentReason::LeaseLost,
        },
        Command::NotSent {
            attempt: attempt(),
            reason: NotSentReason::Revoked,
        },
        Command::NotSent {
            attempt: attempt(),
            reason: NotSentReason::Held,
        },
        Command::Started {
            attempt: attempt(),
            session: format!("s-{}", attempt().run_id),
        },
        Command::SendUnknown {
            attempt: attempt(),
            code: "CLAIM_UNCONFIRMED_AT_RESTART".to_owned(),
        },
        Command::Steered { attempt: attempt() },
        Command::SteerUnknown {
            attempt: attempt(),
            code: "STEER_UNCONFIRMED".to_owned(),
        },
        Command::SteerRefused { attempt: attempt() },
    ]
}

fn run_results(scope: &Scope, attempt: &Attempt) -> Vec<Command> {
    let ok = scope.waits.iter().map(|waits| RunOutcome::Ok {
        response: "r".to_owned(),
        waits: waits.clone(),
    });
    let others = [
        RunOutcome::Failed {
            no_harness_left: false,
            failure: failure(),
        },
        RunOutcome::Failed {
            no_harness_left: true,
            failure: failure(),
        },
        RunOutcome::Interrupted { failure: failure() },
        RunOutcome::Unknown {
            code: "PTY_RUN_LOST".to_owned(),
        },
    ];
    ok.chain(others)
        .map(|outcome| Command::RunEnded {
            attempt: attempt.clone(),
            outcome,
            usage: None,
        })
        .chain([Command::Asked {
            detail: None,
            attempt: attempt.clone(),
        }])
        .collect()
}

fn current_attempt(w: &Work) -> Option<Attempt> {
    let d = w.attempt()?;
    Some(Attempt {
        request: d.request,
        generation: d.generation,
        run_id: d.run_id.clone().unwrap_or_default(),
    })
}

fn run_attempt(w: &Work) -> Option<Attempt> {
    let run = w.run.as_ref()?;
    Some(Attempt {
        request: *run.requests.last()?,
        generation: w.generation,
        run_id: run.run_id.clone(),
    })
}

/// Results of an earlier send, run or request: each must be refused.
fn late(scope: &Scope, sim: &Sim) -> Vec<Command> {
    let w = &sim.work;
    let now = current_attempt(w)
        .or_else(|| run_attempt(w))
        .unwrap_or(Attempt {
            request: RequestId {
                revision: w.request_revision,
                ordinal: 0,
            },
            generation: w.generation,
            run_id: "earlier".to_owned(),
        });
    let other_request = Attempt {
        request: RequestId {
            revision: 0,
            ordinal: 0,
        },
        ..now.clone()
    };
    let other_run = Attempt {
        run_id: "earlier".to_owned(),
        ..now.clone()
    };
    let other_generation = Attempt {
        generation: now.generation - 1,
        ..now.clone()
    };
    let mut commands = Vec::new();
    for attempt in [other_request, other_run, other_generation] {
        commands.extend(send_results(&attempt));
        commands.extend(run_results(scope, &attempt));
    }
    // A dependency nothing waits for any more.
    for dependency in [child(), event()] {
        if !w.waits.iter().any(|wait| wait.dependency == dependency) {
            commands.extend([false, true].map(|failed| Command::DependencyEnded {
                dependency: dependency.clone(),
                failed,
            }));
        }
    }
    let old = w.request_revision - 1;
    commands.extend([
        Command::ObservedEnded {
            request: RequestId {
                revision: 0,
                ordinal: 0,
            },
            generation: w.generation,
            pane_gone: false,
        },
        Command::CheckPassed {
            request_revision: old,
            evidence_id: "old".to_owned(),
        },
        Command::CheckFailed {
            request_revision: old,
            correction: "old".to_owned(),
        },
        Command::Finish {
            request_revision: old,
        },
    ]);
    commands
}

fn actions(scope: &Scope, sim: &Sim) -> Vec<Action> {
    let w = &sim.work;
    let revision = w.revision;
    let request_revision = w.request_revision;
    let mut commands = vec![Command::Claim {
        run_id: format!(
            "r{}.{}.{}",
            w.request_revision, w.next_ordinal, w.generation
        ),
        harness_id: "omo".to_owned(),
        account_id: String::new(),
    }];
    if let Some(attempt) = current_attempt(w) {
        commands.extend(send_results(&attempt));
    }
    if let Some(attempt) = run_attempt(w) {
        commands.extend(run_results(scope, &attempt));
    }
    if let Some(binding) = &w.binding {
        commands.extend([false, true].map(|pane_gone| Command::ObservedEnded {
            request: binding.request,
            generation: w.generation,
            pane_gone,
        }));
    }
    commands.extend([
        Command::Steer {
            harness_can_steer: true,
        },
        Command::Steer {
            harness_can_steer: false,
        },
        Command::CheckPassed {
            request_revision,
            evidence_id: "ev".to_owned(),
        },
        Command::CheckFailed {
            request_revision,
            correction: "fix".to_owned(),
        },
        Command::Finish { request_revision },
        Command::ClockRetry,
        Command::Pause { revision },
        Command::Resume { revision },
    ]);
    for grant_present in [true, false] {
        commands.extend([
            Command::Retry {
                revision,
                grant_present,
            },
            Command::Approve {
                revision,
                grant_present,
            },
        ]);
    }
    for resolution in [SendResolution::Resend, SendResolution::Delivered] {
        commands.push(Command::ResolveSend {
            revision,
            resolution,
        });
    }
    for cancelled_with in [Vec::new(), vec!["plan".to_owned()]] {
        commands.push(Command::Cancel {
            revision,
            cancelled_with: cancelled_with.clone(),
        });
    }
    // Answering a finished worker's question is a correction, however many came before.
    let asked = w.blocks.iter().any(|b| {
        b.reference == Some(BlockRef::NothingToSend)
            || (b.kind == BlockKind::WorkerQuestion && b.reference.is_none())
    });
    if sim.corrections < scope.corrections || asked {
        commands.push(Command::Correct {
            revision,
            text: format!("c{}", (sim.corrections + 1).min(2)),
        });
    }
    // Kinds with their own command are refused here.
    for kind in [
        BlockKind::OwnerPause,
        BlockKind::UnknownSend,
        BlockKind::WorkerQuestion,
        BlockKind::ObjectionWindow,
    ] {
        commands.push(Command::OpenBlock {
            kind,
            reference: None,
            detail: None,
        });
    }
    for (kind, reference) in &scope.opens {
        let again = w
            .blocks
            .iter()
            .any(|b| b.kind == *kind && b.reference == *reference);
        if again || w.blocks.len() < scope.max_open {
            commands.push(Command::OpenBlock {
                kind: *kind,
                reference: reference.clone(),
                detail: None,
            });
        }
    }
    for dependency in [child(), event()] {
        commands.extend([false, true].map(|failed| Command::DependencyEnded {
            dependency: dependency.clone(),
            failed,
        }));
    }
    let mut actions = Vec::new();
    for b in &w.blocks {
        commands.push(Command::CloseBlock {
            kind: b.kind,
            reference: b.reference.clone(),
        });
        commands.push(Command::Overdue { block_id: b.id });
        if b.kind == BlockKind::OwnerDecision {
            commands.push(Command::ReleasePartHold {
                reference: b.reference.clone(),
            });
        }
        if let Some(BlockRef::Request(request)) = b.reference {
            commands.push(Command::Answer {
                revision,
                request,
                text: "yes".to_owned(),
            });
        }
        if b.escalate_at_ms.is_some_and(|due| due > NOW) {
            actions.push(Action::Due(b.id));
        }
        // Each block's reminder is its own, so one open block shows it.
        if scope.reminders
            && w.blocks.len() == 1
            && !b.reminded
            && b.told_at_ms
                .is_some_and(|t| t.saturating_add(REMINDER_DELAY_MS) > NOW)
        {
            actions.push(Action::Day(b.id));
        }
    }
    if w.retry_not_before_ms.is_some_and(|due| due > NOW) {
        actions.push(Action::Backoff);
    }
    actions.extend(commands.into_iter().map(Action::Do));
    actions
}

fn elapse(sim: &Sim, action: &Action) -> Sim {
    let mut next = sim.clone();
    let w = &mut next.work;
    match action {
        Action::Due(id) => {
            for b in w.blocks.iter_mut().filter(|b| b.id == *id) {
                b.escalate_at_ms = Some(NOW);
            }
        }
        Action::Day(id) => {
            for b in w.blocks.iter_mut().filter(|b| b.id == *id) {
                b.told_at_ms = Some(NOW - REMINDER_DELAY_MS);
            }
        }
        Action::Backoff => w.retry_not_before_ms = Some(NOW),
        Action::Do(_) => {}
    }
    next
}

/// Steps the hub takes by itself: no owner and no lucky outside event.
fn is_own_step(action: &Action) -> bool {
    match action {
        Action::Due(_) | Action::Day(_) | Action::Backoff => true,
        Action::Do(command) => matches!(
            command,
            Command::Claim { .. }
                | Command::NotSent { .. }
                | Command::Started { .. }
                | Command::SendUnknown { .. }
                | Command::Steer { .. }
                | Command::Steered { .. }
                | Command::SteerUnknown { .. }
                | Command::SteerRefused { .. }
                | Command::RunEnded { .. }
                | Command::ObservedEnded { .. }
                | Command::CheckPassed { .. }
                | Command::CheckFailed { .. }
                | Command::Finish { .. }
                | Command::ClockRetry
                | Command::Overdue { .. }
        ),
    }
}

struct Node {
    sim: Sim,
    from: Option<(usize, Action)>,
    root: &'static str,
}

#[derive(Default)]
struct Report {
    states: usize,
    edges: usize,
    fault: Option<String>,
    run_states: BTreeSet<&'static str>,
    pairs: BTreeSet<String>,
    /// Some state carried two earlier instructions of one run.
    steered_twice: bool,
}

fn path(nodes: &[Node], mut at: usize) -> String {
    let mut steps = Vec::new();
    while let Some((from, action)) = &nodes[at].from {
        steps.push(format!("{action:?}"));
        at = *from;
    }
    steps.push(nodes[at].root.to_owned());
    steps.reverse();
    steps.join("\n  > ")
}

/// Marks every node that reaches a marked one backwards along `back`.
fn spread(marked: &mut [bool], back: &[Vec<usize>]) {
    let mut walk: Vec<usize> = (0..marked.len()).filter(|i| marked[*i]).collect();
    while let Some(at) = walk.pop() {
        for &from in &back[at] {
            if !marked[from] {
                marked[from] = true;
                walk.push(from);
            }
        }
    }
}

fn explore(scope: &Scope, defect: Defect) -> Report {
    let mut report = Report::default();
    let mut nodes: Vec<Node> = Vec::new();
    let mut seen: HashMap<Sim, usize> = HashMap::new();
    let mut own: Vec<Vec<usize>> = Vec::new();
    let mut any: Vec<Vec<usize>> = Vec::new();
    for (root, sim) in &scope.inits {
        seen.insert(key(sim), nodes.len());
        nodes.push(Node {
            sim: sim.clone(),
            from: None,
            root,
        });
        own.push(Vec::new());
        any.push(Vec::new());
    }
    let mut at = 0;
    while at < nodes.len() {
        let sim = nodes[at].sim.clone();
        report.run_states.insert(sim.work.run_state());
        report.steered_twice |= sim.work.dispatches.iter().any(|d| d.earlier.len() == 2);
        let mut kinds: Vec<BlockKind> = sim.work.blocks.iter().map(|b| b.kind).collect();
        kinds.sort_unstable();
        kinds.dedup();
        report
            .pairs
            .insert(format!("{:?} {kinds:?}", sim.work.phase));
        if let Some(why) = broken(&sim) {
            report.fault = Some(format!("{why}\n  {}", path(&nodes, at)));
            break;
        }
        for command in late(scope, &sim) {
            if issue(&sim, &command, defect).is_ok() {
                report.fault = Some(format!(
                    "a late result was accepted\n  {}\n  > {command:?}",
                    path(&nodes, at)
                ));
                break;
            }
        }
        if report.fault.is_some() {
            break;
        }
        for action in actions(scope, &sim) {
            let next = match &action {
                Action::Do(command) => {
                    let Ok(change) = issue(&sim, command, defect) else {
                        continue;
                    };
                    let next = follow(&sim, command, &change);
                    if let Some(why) = broken_step(&sim, command, &change, &next) {
                        report.fault =
                            Some(format!("{why}\n  {}\n  > {command:?}", path(&nodes, at)));
                        break;
                    }
                    next
                }
                Action::Due(_) | Action::Day(_) | Action::Backoff => elapse(&sim, &action),
            };
            report.edges += 1;
            let mine = is_own_step(&action);
            let to = *seen.entry(key(&next)).or_insert_with(|| {
                nodes.push(Node {
                    sim: next,
                    from: Some((at, action)),
                    root: "",
                });
                own.push(Vec::new());
                any.push(Vec::new());
                nodes.len() - 1
            });
            if to != at {
                any[to].push(at);
                if mine {
                    own[to].push(at);
                }
            }
        }
        if report.fault.is_some() {
            break;
        }
        at += 1;
    }
    report.states = nodes.len();
    if report.fault.is_none() && scope.liveness {
        // No silent parking: by itself the hub reaches the end or a notice about what stops it.
        let mut heard: Vec<bool> = nodes
            .iter()
            .map(|n| n.sim.work.phase.is_final() || n.sim.work.blocks.iter().any(told))
            .collect();
        spread(&mut heard, &own);
        // Every open item can still be finished.
        let mut finishes: Vec<bool> = nodes
            .iter()
            .map(|n| n.sim.work.phase == Phase::Done)
            .collect();
        spread(&mut finishes, &any);
        if let Some(stuck) = heard.iter().position(|ok| !ok) {
            report.fault = Some(format!(
                "stopped forever without telling the owner\n  {}",
                path(&nodes, stuck)
            ));
        } else if let Some(dead) =
            (0..nodes.len()).find(|i| !finishes[*i] && !nodes[*i].sim.work.phase.is_final())
        {
            report.fault = Some(format!("can never finish\n  {}", path(&nodes, dead)));
        }
    }
    report
}

#[test]
fn every_reachable_state_keeps_the_rules() {
    let started = Instant::now();
    let mut run_states = BTreeSet::new();
    let mut pairs = BTreeSet::new();
    let mut states = 0;
    let scopes = scopes();
    let reports = std::thread::scope(|threads| {
        let running: Vec<_> = scopes
            .iter()
            .map(|scope| {
                threads.spawn(move || {
                    let clock = Instant::now();
                    (explore(scope, Defect::None), clock.elapsed())
                })
            })
            .collect();
        running
            .into_iter()
            .map(|run| run.join().expect("exploration"))
            .collect::<Vec<_>>()
    });
    for (scope, (report, took)) in scopes.iter().zip(reports) {
        println!(
            "run {}: {} states, {} edges, {took:?}",
            scope.name, report.states, report.edges
        );
        if let Some(fault) = report.fault {
            panic!("run {}: {fault}", scope.name);
        }
        states += report.states;
        if scope.name == "flow" {
            assert!(report.steered_twice, "no run was steered twice");
        }
        run_states.extend(report.run_states);
        pairs.extend(report.pairs);
    }
    println!("total states: {states} in {:?}", started.elapsed());
    println!("run_state names ({}): {run_states:?}", run_states.len());
    println!("phase and open block kinds: {}", pairs.len());
    for pair in &pairs {
        println!("PAIR {pair}");
    }
    assert_eq!(run_states.len(), 12, "{run_states:?}");
}

#[test]
fn a_stale_session_is_never_called_delivered() {
    let report = explore(&chosen_scope(), Defect::None);
    println!("chosen pane: {} states", report.states);
    if let Some(fault) = report.fault {
        panic!("{fault}");
    }
}

#[test]
fn the_rules_catch_every_seeded_defect() {
    let [flow, ..] = scopes();
    for defect in [
        Defect::SplitRunEnd,
        Defect::SilentFence,
        Defect::NoticeAfterCommit,
        Defect::AutoResend,
        Defect::NoEscalation,
        Defect::StaleCheck,
        Defect::SteerThenCommit,
        Defect::NoRequeue,
    ] {
        let fault = explore(&flow, defect).fault;
        let fault = fault.unwrap_or_else(|| panic!("{defect:?} was not caught"));
        println!("SEEDED {defect:?}: CAUGHT\n  {fault}");
    }
}
