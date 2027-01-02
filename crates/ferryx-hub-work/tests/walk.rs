//! Random commands over several related goals: after every command the tables hold what the pure
//! model says, and every command is all or nothing.

mod support;

use std::collections::{BTreeMap, BTreeSet};

use ferryx_hub_core::supervisor::SupervisorError;
use ferryx_hub_work::store::{Applied, StoreError};
use ferryx_hub_work::{
    decide, project_run_state, Attempt, BlockKind, BlockRef, Command, Dependency, DependencyState,
    Effect, ImpossibleWait, LaneStatus, NotSentReason, Phase, Refusal, RequestId, RunFailure,
    RunOutcome, SendResolution, TextSource, WaitRequest, Work,
};
use support::{goal_uuid, Admit, Db, NOW};

const KINDS: [&str; 31] = [
    "Admit",
    "ObservedEnded",
    "Claim",
    "NotSent",
    "Started",
    "SendUnknown",
    "Steer",
    "Steered",
    "SteerUnknown",
    "SteerRefused",
    "Asked",
    "RunEnded",
    "CheckPassed",
    "CheckFailed",
    "Finish",
    "Overdue",
    "OpenBlock",
    "CloseBlock",
    "DependencyEnded",
    "ClockRetry",
    "ReleasePartHold",
    "Pause",
    "Resume",
    "Correct",
    "Retry",
    "Approve",
    "Answer",
    "ResolveSend",
    "Cancel",
    // Outcomes the walk must reach, counted beside the commands.
    "planApproved",
    "partCancelled",
];

fn kind(command: &Command) -> &'static str {
    match command {
        Command::Admit { .. } => "Admit",
        Command::ObservedEnded { .. } => "ObservedEnded",
        Command::Claim { .. } => "Claim",
        Command::NotSent { .. } => "NotSent",
        Command::Started { .. } => "Started",
        Command::SendUnknown { .. } => "SendUnknown",
        Command::Steer { .. } => "Steer",
        Command::Steered { .. } => "Steered",
        Command::SteerUnknown { .. } => "SteerUnknown",
        Command::SteerRefused { .. } => "SteerRefused",
        Command::Asked { .. } => "Asked",
        Command::RunEnded { .. } => "RunEnded",
        Command::CheckPassed { .. } => "CheckPassed",
        Command::CheckFailed { .. } => "CheckFailed",
        Command::Finish { .. } => "Finish",
        Command::Overdue { .. } => "Overdue",
        Command::OpenBlock { .. } => "OpenBlock",
        Command::CloseBlock { .. } => "CloseBlock",
        Command::DependencyEnded { .. } => "DependencyEnded",
        Command::ClockRetry => "ClockRetry",
        Command::ReleasePartHold { .. } => "ReleasePartHold",
        Command::Pause { .. } => "Pause",
        Command::Resume { .. } => "Resume",
        Command::Correct { .. } => "Correct",
        Command::Retry { .. } => "Retry",
        Command::Approve { .. } => "Approve",
        Command::Answer { .. } => "Answer",
        Command::ResolveSend { .. } => "ResolveSend",
        Command::Cancel { .. } => "Cancel",
    }
}

struct Rng(u64);

impl Rng {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        usize::try_from(self.0 % u64::try_from(n).expect("bound")).expect("index")
    }

    fn one_in(&mut self, n: usize) -> bool {
        self.below(n) == 0
    }
}

/// The pure side: every goal as `decide` alone leaves it, and the ids the tables hand out.
#[derive(Clone)]
struct Model {
    goals: BTreeMap<String, Work>,
    /// Plan parts in their order.
    plans: Vec<(String, String)>,
    next_block: u64,
    next_wait: u64,
    cancelling: BTreeSet<String>,
    cancelled: BTreeSet<String>,
    said: Said,
    /// What the current command asks the caller to do after its commit.
    stops: Vec<(String, Attempt)>,
    answers: Vec<(String, RequestId, String)>,
}

/// What the effects alone say the other tables hold.
#[derive(Clone, Default)]
struct Said {
    instructions: BTreeMap<(String, u64, u32), String>,
    notices: BTreeSet<(String, String)>,
    lanes: BTreeMap<String, Vec<String>>,
}

fn snake(status: LaneStatus) -> String {
    let mut name = String::new();
    for c in format!("{status:?}").chars() {
        if c.is_uppercase() && !name.is_empty() {
            name.push('_');
        }
        name.push(c.to_ascii_lowercase());
    }
    name
}

impl Said {
    fn record(&mut self, goal: &str, before: LaneStatus, effects: &[Effect]) {
        let mut lane = before;
        for effect in effects {
            match effect {
                Effect::CreateDispatch { request, compose } => {
                    let text = compose
                        .iter()
                        .map(|source| match source {
                            TextSource::New(text) => text.trim_end().to_owned(),
                            TextSource::Dispatch(r) => self.instructions
                                [&(goal.to_owned(), r.revision, r.ordinal)]
                                .trim_end()
                                .to_owned(),
                        })
                        .collect::<Vec<_>>()
                        .join("\n\n");
                    let key = (goal.to_owned(), request.revision, request.ordinal);
                    self.instructions.insert(key, text);
                }
                Effect::Notice(notice) => {
                    self.notices.insert((goal.to_owned(), notice.key.clone()));
                }
                Effect::Lane(next) if next.status != lane => {
                    lane = next.status;
                    let history = self.lanes.entry(goal.to_owned()).or_default();
                    history.push(snake(lane));
                }
                _ => {}
            }
        }
    }
}

impl Model {
    fn new() -> Self {
        Self {
            goals: BTreeMap::new(),
            plans: Vec::new(),
            next_block: 1,
            next_wait: 1,
            cancelling: BTreeSet::new(),
            cancelled: BTreeSet::new(),
            said: Said::default(),
            stops: Vec::new(),
            answers: Vec::new(),
        }
    }

    /// The goal with what the tables fill in from other rows.
    fn view(&self, goal: &str) -> Work {
        let mut work = self.goals[goal].clone();
        work.next_block_id = self.next_block;
        work.next_wait_id = self.next_wait;
        work.parent = self
            .plans
            .iter()
            .find(|(_, child)| child == goal)
            .map(|(parent, _)| parent.clone());
        work.parts = self
            .plans
            .iter()
            .filter(|(parent, child)| parent == goal && !self.goals[child].phase.is_final())
            .map(|(_, child)| child.clone())
            .collect();
        work
    }

    fn ended(&self, goal: &str) -> Option<bool> {
        match self.goals.get(goal)?.phase {
            Phase::Done => Some(false),
            Phase::Cancelled => Some(true),
            Phase::Queued | Phase::Sending | Phase::Running | Phase::Checking => None,
        }
    }

    fn waits_for(&self, from: &str, to: &str) -> bool {
        let mut seen = BTreeSet::new();
        let mut open = vec![from.to_owned()];
        while let Some(next) = open.pop() {
            for wait in self.goals.get(&next).into_iter().flat_map(|w| &w.waits) {
                if let Dependency::Child(child) = &wait.dependency {
                    if child == to {
                        return true;
                    }
                    if seen.insert(child.clone()) {
                        open.push(child.clone());
                    }
                }
            }
        }
        false
    }

    fn command(&mut self, goal: &str, mut command: Command, now: i64) -> Result<(), Refusal> {
        let work = self.view(goal);
        match &mut command {
            Command::Cancel { cancelled_with, .. } => {
                if self.cancelling.is_empty() {
                    let mut plan = vec![goal.to_owned()];
                    while let Some(next) = plan.pop() {
                        plan.extend(self.view(&next).parts);
                        self.cancelling.insert(next);
                    }
                }
                *cancelled_with = self
                    .cancelling
                    .iter()
                    .filter(|id| *id != goal)
                    .cloned()
                    .collect();
            }
            Command::RunEnded {
                outcome: RunOutcome::Ok { waits, .. },
                ..
            } => {
                for wait in waits {
                    if let WaitRequest::Dependency(Dependency::Child(child), state) = wait {
                        *state = if child == goal {
                            DependencyState::Impossible(ImpossibleWait::SelfWait)
                        } else if !self.goals.contains_key(child) {
                            DependencyState::Impossible(ImpossibleWait::UnknownGoal)
                        } else if self.waits_for(child, goal) {
                            DependencyState::Impossible(ImpossibleWait::WaitCycle)
                        } else {
                            match self.ended(child) {
                                Some(true) => DependencyState::Failed,
                                Some(false) => DependencyState::Finished,
                                None => DependencyState::Pending,
                            }
                        };
                    }
                }
            }
            _ => {}
        }
        self.execute(goal, &work, &command, now)?;
        if let Command::OpenBlock {
            reference: Some(BlockRef::Dependency(Dependency::Child(child))),
            ..
        } = &command
        {
            if let Some(failed) = self.ended(child) {
                let dependency = Dependency::Child(child.clone());
                self.command(goal, Command::DependencyEnded { dependency, failed }, now)?;
            }
        }
        Ok(())
    }

    fn execute(
        &mut self,
        goal: &str,
        work: &Work,
        command: &Command,
        now: i64,
    ) -> Result<(), Refusal> {
        let change = decide(work, command, now)?;
        if change.effects.is_empty() {
            return Ok(());
        }
        if matches!(command, Command::Cancel { .. }) {
            self.cancelled.insert(goal.to_owned());
        }
        self.said.record(goal, work.lane.status, &change.effects);
        self.next_block = change.next.next_block_id;
        self.next_wait = change.next.next_wait_id;
        self.goals.insert(goal.to_owned(), change.next);
        for effect in &change.effects {
            match effect {
                Effect::StopWorker { attempt } => {
                    self.stops.push((goal.to_owned(), attempt.clone()));
                }
                Effect::Answer { request, text } => {
                    self.answers.push((goal.to_owned(), *request, text.clone()));
                }
                Effect::CancelPart { goal_id } => {
                    let Command::Cancel { cause, .. } = command else {
                        panic!("only a cancel cancels parts");
                    };
                    if self.cancelling.remove(goal_id) && self.ended(goal_id).is_none() {
                        let part = self.view(goal_id);
                        let cancel = Command::Cancel {
                            revision: part.revision,
                            cause: *cause,
                            cancelled_with: self
                                .cancelled
                                .union(&self.cancelling)
                                .cloned()
                                .collect(),
                        };
                        self.execute(goal_id, &part, &cancel, now)?;
                    }
                }
                Effect::ReleasePartHold { goal_id, reference } => {
                    let release = Command::ReleasePartHold {
                        reference: reference.clone(),
                    };
                    self.command(goal_id, release, now)?;
                }
                Effect::GoalEnded { failed, except } => {
                    let waiting: Vec<String> = self
                        .goals
                        .iter()
                        .filter(|(id, w)| {
                            !w.phase.is_final()
                                && !except.contains(id)
                                && w.waits
                                    .iter()
                                    .any(|x| x.dependency == Dependency::Child(goal.to_owned()))
                        })
                        .map(|(id, _)| id.clone())
                        .collect();
                    for waiter in waiting {
                        let ended = Command::DependencyEnded {
                            dependency: Dependency::Child(goal.to_owned()),
                            failed: *failed,
                        };
                        self.command(&waiter, ended, now)?;
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }
}

/// Every command worth trying on `work`, accepted or not.
fn candidates(
    work: &Work,
    others: &[String],
    rng: &mut Rng,
    now: i64,
    step: usize,
) -> Vec<Command> {
    let revision = if rng.one_in(30) {
        work.revision + 1
    } else {
        work.revision
    };
    let other = &others[rng.below(others.len())];
    let child = Dependency::Child(other.clone());
    let event = Dependency::Event("ci".to_owned());
    let dependency = if rng.one_in(3) { event } else { child.clone() };
    let grant_present = !rng.one_in(3);
    let mut found = vec![
        Command::Claim {
            run_id: format!("run-{step}"),
            harness_id: "omo".to_owned(),
            account_id: String::new(),
        },
        Command::Steer {
            harness_can_steer: !rng.one_in(8),
        },
        Command::ClockRetry,
        Command::Pause { revision },
        Command::Resume { revision },
        Command::Correct {
            revision,
            text: format!("correction {step}"),
        },
        Command::Retry {
            revision,
            grant_present,
        },
        Command::Approve {
            revision,
            grant_present,
        },
        Command::Cancel {
            revision,
            cause: ferryx_hub_work::CancelCause::Owner,
            cancelled_with: Vec::new(),
        },
        Command::ResolveSend {
            revision,
            resolution: if rng.one_in(2) {
                SendResolution::Resend
            } else {
                SendResolution::Delivered
            },
        },
        Command::CheckPassed {
            request_revision: work.request_revision,
            evidence_id: format!("evidence-{step}"),
        },
        Command::CheckFailed {
            request_revision: work.request_revision,
            correction: format!("fix {step}"),
        },
        Command::Finish {
            request_revision: work.request_revision,
        },
        Command::DependencyEnded {
            dependency: dependency.clone(),
            failed: rng.one_in(2),
        },
    ];
    for block in &work.blocks {
        found.push(Command::Overdue { block_id: block.id });
        found.push(Command::CloseBlock {
            kind: block.kind,
            reference: block.reference.clone(),
        });
        if let Some(BlockRef::Request(request)) = block.reference {
            found.push(Command::Answer {
                revision,
                request,
                text: "yes".to_owned(),
            });
        }
        if block.kind == BlockKind::OwnerDecision {
            found.push(Command::ReleasePartHold {
                reference: block.reference.clone(),
            });
        }
    }
    for wait in &work.waits {
        found.push(Command::DependencyEnded {
            dependency: wait.dependency.clone(),
            failed: rng.one_in(3),
        });
    }
    let open = match rng.below(10) {
        0 => (BlockKind::CeilingPause, None),
        1 => (BlockKind::RunFailed, None),
        2 => (BlockKind::CheckerUnavailable, None),
        3 => (
            dependency.block_kind(),
            Some(BlockRef::Dependency(dependency.clone())),
        ),
        4 => (BlockKind::OwnerDecision, Some(BlockRef::RemoteHostUnmapped)),
        5 => (BlockKind::LimitReached, None),
        6 => (BlockKind::GrantMissing, None),
        7 => (BlockKind::SetupMissing, None),
        8 => (BlockKind::HostUnreachable, None),
        _ => (BlockKind::Capacity, None),
    };
    found.push(Command::OpenBlock {
        kind: open.0,
        reference: open.1,
        detail: None,
    });
    if let Some(binding) = work.binding.as_ref().filter(|b| b.observed) {
        found.push(Command::ObservedEnded {
            request: binding.request,
            generation: work.generation,
            pane_gone: rng.one_in(2),
        });
    }
    let attempt = work.attempt().and_then(|d| {
        Some(Attempt {
            request: d.request,
            generation: d.generation,
            run_id: d.run_id.clone()?,
        })
    });
    let live = work.run.as_ref().and_then(|run| {
        Some(Attempt {
            request: *run.requests.last()?,
            generation: work.generation,
            run_id: run.run_id.clone(),
        })
    });
    if let Some(attempt) = attempt {
        let reason = [
            NotSentReason::Refused,
            NotSentReason::LeaseLost,
            NotSentReason::Revoked,
            NotSentReason::Held,
        ][rng.below(3)];
        found.extend([
            Command::NotSent {
                attempt: attempt.clone(),
                reason,
            },
            Command::Started {
                attempt: attempt.clone(),
                session: format!("session-{}", work.goal_id),
            },
            Command::SendUnknown {
                attempt: attempt.clone(),
                code: "NO_ANSWER".to_owned(),
            },
            Command::Steered {
                attempt: attempt.clone(),
            },
            Command::SteerUnknown {
                attempt: attempt.clone(),
                code: "NO_ANSWER".to_owned(),
            },
            Command::SteerRefused { attempt },
        ]);
    }
    if let Some(attempt) = live {
        let failure = RunFailure {
            code: "BROKE".to_owned(),
            text: "it broke".to_owned(),
        };
        let waits = match rng.below(5) {
            0 => vec![WaitRequest::WorkerBlocked],
            1 => vec![WaitRequest::Dependency(child, DependencyState::Pending)],
            2 => vec![WaitRequest::Dependency(
                dependency,
                DependencyState::Pending,
            )],
            _ => Vec::new(),
        };
        let outcome = match rng.below(8) {
            0 => RunOutcome::Failed {
                no_harness_left: rng.one_in(2),
                failure,
            },
            1 => RunOutcome::Interrupted { failure },
            2 => RunOutcome::Unknown {
                code: "PTY_RUN_LOST".to_owned(),
            },
            _ => RunOutcome::Ok {
                response: format!("done {step}"),
                waits,
            },
        };
        found.push(Command::Asked {
            detail: None,
            attempt: attempt.clone(),
        });
        found.push(Command::RunEnded {
            attempt,
            outcome,
            usage: (!rng.one_in(4)).then_some(100),
        });
    }
    // Stale results are tried too, now and then.
    if rng.one_in(50) {
        found.push(Command::Finish {
            request_revision: work.request_revision + 1,
        });
    }
    let _ = now;
    found
}

/// How often a command is picked among the accepted ones: what ends a goal is rarer.
fn weight(command: &Command) -> usize {
    match command {
        Command::Cancel { .. } => 1,
        Command::Pause { .. } | Command::OpenBlock { .. } | Command::Correct { .. } => 5,
        Command::Finish { .. } | Command::CheckPassed { .. } | Command::Started { .. } => 60,
        Command::Claim { .. } | Command::RunEnded { .. } => 40,
        _ => 20,
    }
}

struct Walk {
    db: Db,
    model: Model,
    rng: Rng,
    now: i64,
    live: Vec<String>,
    admitted: u64,
    counts: BTreeMap<&'static str, usize>,
    /// Successful commands of each kind still to be replayed with a failure at every write.
    faults: usize,
    faulted: BTreeMap<&'static str, usize>,
    writes_aborted: usize,
}

impl Walk {
    async fn new(seed: u64, faults: usize) -> Self {
        let db = Db::new().await;
        if faults > 0 {
            db.arm_faults().await;
        }
        Self {
            db,
            model: Model::new(),
            rng: Rng(seed),
            now: NOW,
            live: Vec::new(),
            admitted: 0,
            counts: BTreeMap::new(),
            faults,
            faulted: BTreeMap::new(),
            writes_aborted: 0,
        }
    }

    fn count(&mut self, name: &'static str) {
        *self.counts.entry(name).or_default() += 1;
    }

    /// Runs `call` with a failure at its first, second, ... write until none is left to fail,
    /// checking that each failure left every row as it was.
    async fn all_or_nothing<F, Fut>(
        &mut self,
        name: &'static str,
        call: F,
    ) -> Result<Applied, StoreError>
    where
        F: Fn() -> Fut,
        Fut: std::future::Future<Output = Result<Applied, StoreError>>,
    {
        if self.faulted.get(name).copied().unwrap_or(0) >= self.faults {
            return call().await;
        }
        let before = self.db.dump().await;
        for write in 1.. {
            self.db.fail_at(write).await;
            let result = call().await;
            self.db.fail_at(0).await;
            match result {
                Err(StoreError::Sql(error)) if error.to_string().contains("INJECTED") => {
                    assert_eq!(
                        self.db.dump().await,
                        before,
                        "{name}: write {write} left rows"
                    );
                    self.writes_aborted += 1;
                }
                other => {
                    if other.is_ok() && write > 1 {
                        *self.faulted.entry(name).or_default() += 1;
                    }
                    return other;
                }
            }
        }
        unreachable!("the writes of one command are finite")
    }

    async fn admit(&mut self) {
        self.admitted += 1;
        let n = self.admitted;
        let parent = (!self.live.is_empty() && self.rng.one_in(3))
            .then(|| self.live[self.rng.below(self.live.len())].clone());
        let code = Some(BlockRef::Code("PLAN_APPROVAL".to_owned()));
        let blocks = match self.rng.below(8) {
            0 | 1 => vec![(BlockKind::OwnerDecision, code.clone())],
            2 => vec![(BlockKind::GrantMissing, None)],
            3 => vec![(BlockKind::SetupMissing, None)],
            _ => Vec::new(),
        };
        let how = Admit {
            observed: self.rng.one_in(6),
            chosen: self.rng.one_in(5),
            blocks,
        };
        let now = self.now;
        let db = Db {
            pool: self.db.pool.clone(),
            revocations: Default::default(),
        };
        self.all_or_nothing("Admit", || db.try_admit(n, &how, now))
            .await
            .expect("admitted");
        let id = goal_uuid(n).to_string();
        let command = Command::Admit {
            chosen: (how.chosen && !how.observed).then(|| format!("pane-{n}")),
            instruction: "do it".to_owned(),
            observed: how.observed.then(|| format!("pane-{n}")),
            blocks: how.blocks.clone(),
        };
        let mut fresh = Work::new(&id);
        fresh.max_rework = 2;
        fresh.next_block_id = self.model.next_block;
        let change = decide(&fresh, &command, now).expect("admit");
        self.model
            .said
            .record(&id, fresh.lane.status, &change.effects);
        let next = change.next;
        self.model.next_block = next.next_block_id;
        self.model.goals.insert(id.clone(), next);
        if let Some(parent) = parent {
            self.db.part(&parent, &id, n).await;
            self.model.plans.push((parent, id.clone()));
        }
        self.live.push(id);
        self.count("Admit");
        let goal = self.live.last().expect("admitted").clone();
        self.compare(&[goal]).await;
    }

    async fn compare(&self, goals: &[String]) {
        for goal in goals {
            let stored = self.db.load(goal).await;
            let mut expected = self.model.view(goal);
            expected.next_block_id = stored.next_block_id;
            expected.next_wait_id = stored.next_wait_id;
            assert_eq!(stored, expected, "goal {goal}");
            let run_state: String =
                sqlx::query_scalar("SELECT run_state FROM supervisor_goals WHERE goal_id = ?")
                    .bind(goal)
                    .fetch_one(&self.db.pool)
                    .await
                    .expect("run state");
            assert_eq!(run_state, project_run_state(stored.phase, &stored.blocks));
        }
    }

    async fn compare_rows(&self) {
        type Row = (String, i64, i64, String);
        let rows: Vec<Row> = sqlx::query_as(
            "SELECT goal_id, goal_revision, ordinal, instruction FROM supervisor_dispatches",
        )
        .fetch_all(&self.db.pool)
        .await
        .expect("dispatches");
        let stored: BTreeMap<(String, u64, u32), String> = rows
            .into_iter()
            .map(|(goal, revision, ordinal, text)| {
                let revision = u64::try_from(revision).expect("revision");
                let ordinal = u32::try_from(ordinal).expect("ordinal");
                ((goal, revision, ordinal), text)
            })
            .collect();
        assert_eq!(stored, self.model.said.instructions);
        let notices: Vec<(String, String)> =
            sqlx::query_as("SELECT goal_id, notice_key FROM work_outbox")
                .fetch_all(&self.db.pool)
                .await
                .expect("outbox");
        let notices: BTreeSet<(String, String)> = notices.into_iter().collect();
        assert_eq!(notices, self.model.said.notices);
        let history: Vec<(String, String)> = sqlx::query_as(
            "SELECT g.goal_id, h.to_status FROM lane_history h
               JOIN supervisor_goals g ON g.lane_key = h.lane_key ORDER BY h.rowid",
        )
        .fetch_all(&self.db.pool)
        .await
        .expect("history");
        let mut lanes: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for (goal, status) in history {
            lanes.entry(goal).or_default().push(status);
        }
        assert_eq!(lanes, self.model.said.lanes);
    }

    async fn step(&mut self, step: usize) {
        self.live
            .retain(|g| !self.model.goals[g].phase.is_final() || !self.rng.0.is_multiple_of(7));
        let open = self
            .live
            .iter()
            .filter(|g| !self.model.goals[*g].phase.is_final())
            .count();
        if open < 3 || (open < 6 && self.rng.one_in(20)) {
            self.admit().await;
            return;
        }
        // Time passes: sometimes a moment, sometimes past every limit and reminder.
        self.now += match self.rng.below(20) {
            0 => 90_000_000,
            1..=5 => 400_000,
            _ => 1_000,
        };
        let goals: Vec<String> = self
            .live
            .iter()
            .filter(|g| !self.model.goals[*g].phase.is_final())
            .cloned()
            .collect();
        let goal = goals[self.rng.below(goals.len())].clone();
        let work = self.model.view(&goal);
        let others = self.live.clone();
        let tried = candidates(&work, &others, &mut self.rng, self.now, step);
        let accepted: Vec<&Command> = tried
            .iter()
            .filter(|c| decide(&work, c, self.now).is_ok_and(|change| !change.effects.is_empty()))
            .collect();
        // Mostly what is accepted; now and then anything, to compare the refusals.
        let command = if accepted.is_empty() || self.rng.one_in(10) {
            tried[self.rng.below(tried.len())].clone()
        } else {
            let total: usize = accepted.iter().map(|c| weight(c)).sum();
            let mut pick = self.rng.below(total);
            accepted
                .iter()
                .find(|c| {
                    let hit = pick < weight(c);
                    pick = pick.saturating_sub(weight(c));
                    hit
                })
                .map(|c| (*c).clone())
                .expect("a command")
        };
        self.run(&goal, command).await;
        // Whole tables, so not after every step.
        if step.is_multiple_of(25) {
            self.compare_rows().await;
        }
    }

    async fn run(&mut self, goal: &str, command: Command) {
        let name = kind(&command);
        let now = self.now;
        let before = self.model.clone();
        let mut model = self.model.clone();
        model.cancelling.clear();
        model.cancelled.clear();
        model.stops.clear();
        model.answers.clear();
        let expected = model.command(goal, command.clone(), now);
        let pool = self.db.pool.clone();
        let revocations = std::mem::take(&mut self.db.revocations);
        let db = Db { pool, revocations };
        let context = db.context(now);
        let cascade = match name {
            "Approve" if !before.view(goal).parts.is_empty() => "planApproved",
            "Cancel" if !before.view(goal).parts.is_empty() => "partCancelled",
            _ => name,
        };
        let result = self
            .all_or_nothing(cascade, || {
                ferryx_hub_work::store::apply(&db.pool, &context, goal, command.clone())
            })
            .await;
        self.db.revocations = db.revocations;
        match result {
            Ok(applied) => {
                assert_eq!(expected, Ok(()), "{name} accepted only by the store");
                assert_eq!(applied.stop_workers, model.stops, "{name}: stops");
                assert_eq!(applied.answers, model.answers, "{name}: answers");
                self.model = model;
                if !applied.goals.is_empty() {
                    self.count(name);
                }
                if name == "Approve" && !before.view(goal).parts.is_empty() {
                    self.count("planApproved");
                }
                if name == "Cancel" && applied.goals.len() > 1 {
                    self.count("partCancelled");
                }
                for work in &applied.goals {
                    let mut known = self.model.view(&work.goal_id);
                    known.next_block_id = work.next_block_id;
                    known.next_wait_id = work.next_wait_id;
                    // A goal changed early in the transaction is reported as its command left it.
                    known.parts.clone_from(&work.parts);
                    assert_eq!(*work, known, "{name}: returned goal");
                }
            }
            Err(StoreError::Refused(refusal)) => {
                assert_eq!(expected, Err(refusal), "{name}");
            }
            // The tables know every goal's waits; the pure model of one goal does not.
            Err(StoreError::Supervisor(
                SupervisorError::WaitCycle { .. } | SupervisorError::SelfWait(_),
            )) => {}
            Err(error) => panic!("{name}: {error}"),
        }
        let live = self.live.clone();
        self.compare(&live).await;
    }
}

#[tokio::test]
async fn the_tables_hold_what_the_model_says_after_every_command() {
    let mut total: BTreeMap<&str, usize> = BTreeMap::new();
    for seed in [0x5eed_0001_u64, 0x5eed_0002, 0x5eed_0003, 0x5eed_0004] {
        let mut walk = Walk::new(seed, 0).await;
        for step in 0..1_500 {
            walk.step(step).await;
        }
        walk.compare_rows().await;
        for (name, n) in walk.counts {
            *total.entry(name).or_default() += n;
        }
    }
    println!("applied over 6000 commands: {total:?}");
    let missing: Vec<&str> = KINDS
        .into_iter()
        .filter(|k| !total.contains_key(k))
        .collect();
    assert_eq!(missing, Vec::<&str>::new());
}

#[tokio::test]
async fn every_command_is_all_or_nothing_at_every_write() {
    let mut walk = Walk::new(0x5eed_0005, 3).await;
    let commands = &KINDS[..29];
    let outcomes = &KINDS[29..];
    for step in 0..6_000 {
        walk.step(step).await;
        let reached = ["planApproved", "partCancelled"]
            .iter()
            .all(|k| walk.faulted.contains_key(k));
        if reached && commands.iter().all(|k| walk.faulted.contains_key(k)) {
            break;
        }
    }
    println!(
        "aborted writes: {}; commands aborted at every write: {:?}",
        walk.writes_aborted, walk.faulted
    );
    let missing: Vec<&&str> = commands
        .iter()
        .chain(outcomes)
        .filter(|k| !walk.faulted.contains_key(*k))
        .collect();
    assert_eq!(missing, Vec::<&&str>::new());
}
