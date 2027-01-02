//! Command sequences the contract decides, one rule each.

use ferryx_hub_work::{
    decide, Attempt, Block, BlockKind, BlockRef, Change, Command, Dependency, DependencyState,
    DispatchEnd, DispatchMark, DispatchState, Effect, LaneStatus, NotSentReason, Phase, Refusal,
    RequestId, RunEnd, RunFailure, RunOutcome, SendResolution, TextSource, WaitRequest, Work,
};

const NOW: i64 = 1_000_000_000;
const FIRST: RequestId = RequestId {
    revision: 1,
    ordinal: 1,
};

fn at(w: &Work, command: Command, now: i64) -> Result<Change, Refusal> {
    decide(w, &command, now)
}

fn change(w: &Work, command: Command) -> Change {
    at(w, command, NOW).expect("accepted")
}

fn go(w: &Work, command: Command) -> Work {
    change(w, command).next
}

fn refused(w: &Work, command: Command) -> Refusal {
    at(w, command, NOW).expect_err("refused")
}

fn admit_with(w: &Work, observed: bool, blocks: Vec<(BlockKind, Option<BlockRef>)>) -> Work {
    go(
        w,
        Command::Admit {
            chosen: None,
            instruction: "do it".to_owned(),
            observed: observed.then(|| "pane".to_owned()),
            blocks,
        },
    )
}

fn queued() -> Work {
    admit_with(&Work::new("g"), false, Vec::new())
}

fn claim(w: &Work, run_id: &str) -> Work {
    go(
        w,
        Command::Claim {
            run_id: run_id.to_owned(),
            harness_id: "omo".to_owned(),
            account_id: String::new(),
        },
    )
}

fn sending() -> Work {
    claim(&queued(), "r1")
}

/// The send in flight, as a host names it.
fn attempt(w: &Work) -> Attempt {
    let d = w.attempt().expect("an attempt");
    Attempt {
        request: d.request,
        generation: d.generation,
        run_id: d.run_id.clone().expect("a run"),
    }
}

fn started(w: &Work) -> Work {
    go(
        w,
        Command::Started {
            attempt: attempt(w),
            session: "s".to_owned(),
        },
    )
}

fn running() -> Work {
    started(&sending())
}

fn correct(w: &Work, text: &str) -> Work {
    go(
        w,
        Command::Correct {
            revision: w.revision,
            text: text.to_owned(),
        },
    )
}

const STEER: Command = Command::Steer {
    harness_can_steer: true,
};

fn steering() -> Work {
    go(&correct(&running(), "c1"), STEER)
}

fn run_end(w: &Work, outcome: RunOutcome) -> Command {
    let run = w.run.as_ref().expect("a live run");
    Command::RunEnded {
        attempt: Attempt {
            request: *run.requests.last().expect("a request"),
            generation: w.generation,
            run_id: run.run_id.clone(),
        },
        outcome,
        usage: Some(7),
    }
}

fn ok(waits: Vec<WaitRequest>) -> RunOutcome {
    RunOutcome::Ok {
        response: "done".to_owned(),
        waits,
    }
}

fn checking() -> Work {
    let w = running();
    go(&w, run_end(&w, ok(Vec::new())))
}

fn open(w: &Work, kind: BlockKind, reference: Option<BlockRef>) -> Work {
    go(
        w,
        Command::OpenBlock {
            kind,
            reference,
            detail: None,
        },
    )
}

fn pause(w: &Work) -> Command {
    Command::Pause {
        revision: w.revision,
    }
}

fn resolve(w: &Work, resolution: SendResolution) -> Command {
    Command::ResolveSend {
        revision: w.revision,
        resolution,
    }
}

fn cancel(w: &Work) -> Command {
    Command::Cancel {
        revision: w.revision,
        cause: ferryx_hub_work::CancelCause::Owner,
        cancelled_with: Vec::new(),
    }
}

fn composed(change: &Change) -> Vec<TextSource> {
    change
        .effects
        .iter()
        .find_map(|e| match e {
            Effect::CreateDispatch { compose, .. } => Some(compose.clone()),
            _ => None,
        })
        .expect("a new dispatch")
}

fn of(ordinal: u32, revision: u64) -> TextSource {
    TextSource::Dispatch(RequestId { revision, ordinal })
}

fn child(state: DependencyState) -> WaitRequest {
    WaitRequest::Dependency(Dependency::Child("k".to_owned()), state)
}

#[test]
fn d1_second_steer_is_refused_while_first_correction_is_claimed() {
    let w = correct(&steering(), "c2");

    assert!(matches!(refused(&w, STEER), Refusal::InvalidCommand(_)));
}

#[test]
fn d2_refused_steer_queues_the_stopped_instruction_with_the_correction() {
    let w = steering();

    let c = change(
        &w,
        Command::SteerRefused {
            attempt: attempt(&w),
        },
    );

    let corrected = w.attempt().expect("claimed").request;
    assert_eq!(
        composed(&c),
        vec![of(1, 1), TextSource::Dispatch(corrected)]
    );
    assert_eq!(c.next.ready().map(|d| d.request.ordinal), Some(2));
}

#[test]
fn d3_objection_window_cannot_be_opened_to_skip_the_check() {
    let command = Command::OpenBlock {
        kind: BlockKind::ObjectionWindow,
        reference: None,
        detail: None,
    };

    assert!(matches!(
        refused(&checking(), command),
        Refusal::InvalidCommand(_)
    ));
}

#[test]
fn a_question_found_while_checking_holds_the_verdict_until_a_correction() {
    let held = open(&checking(), BlockKind::WorkerQuestion, None);
    let verdict = Command::CheckPassed {
        request_revision: held.request_revision,
        evidence_id: "e".to_owned(),
    };

    assert_eq!(refused(&held, verdict), Refusal::Blocked);
    assert!(correct(&held, "answer").blocks.is_empty());
    let while_queued = Command::OpenBlock {
        kind: BlockKind::WorkerQuestion,
        reference: None,
        detail: None,
    };
    assert!(matches!(
        refused(&queued(), while_queued),
        Refusal::InvalidPhase(_)
    ));
}

#[test]
fn d4_only_holds_move_revision() {
    let running = running();
    assert_eq!(open(&running, BlockKind::Capacity, None).revision, 1);
    let host = open(&running, BlockKind::HostUnreachable, None);
    assert_eq!(host.revision, 1);
    assert_eq!(
        open(&checking(), BlockKind::CheckerUnavailable, None).revision,
        1
    );
    let held = open(&running, BlockKind::OwnerDecision, None);
    assert_eq!(held.revision, 2);
    assert_eq!(open(&held, BlockKind::OwnerDecision, None), held);
}

#[test]
fn d5_late_send_unknown_of_an_earlier_run_is_stale() {
    let first = sending();
    let w = go(
        &first,
        Command::NotSent {
            attempt: attempt(&first),
            reason: NotSentReason::LeaseLost,
        },
    );
    let w = claim(&w, "r2");

    let late = send_unknown(&first);

    assert_eq!(refused(&w, late), Refusal::Stale);
}

#[test]
fn a_held_send_is_queued_again_without_counting_a_refusal() {
    let first = sending();
    let w = go(
        &first,
        Command::NotSent {
            attempt: attempt(&first),
            reason: NotSentReason::Held,
        },
    );

    let w = go(
        &w,
        Command::OpenBlock {
            kind: BlockKind::SetupMissing,
            reference: None,
            detail: Some("no pane".to_owned()),
        },
    );

    assert_eq!((w.phase, w.refusals), (Phase::Queued, 0));
    assert_eq!(w.retry_not_before_ms, None);
    assert!(w.has_block(BlockKind::SetupMissing));
}

#[test]
fn d6_unknown_run_end_closes_the_run_and_marks_the_dispatch() {
    let w = running();

    let c = change(&w, run_end(&w, unknown()));

    assert!(c.next.run.is_none());
    assert_eq!(
        c.next.attempt().map(|d| d.state),
        Some(DispatchState::Uncertain)
    );
    assert!(c.next.has_block(BlockKind::UnknownSend));
}

#[test]
fn d7_proven_unsent_work_cannot_be_resolved_as_delivered() {
    let w = sending();
    let named = attempt(&w);
    let w = go(
        &w,
        Command::SendUnknown {
            attempt: named.clone(),
            code: "CLAIM_UNCONFIRMED_AT_RESTART".to_owned(),
        },
    );
    let w = go(
        &w,
        Command::NotSent {
            attempt: named,
            reason: NotSentReason::Refused,
        },
    );

    let command = resolve(&w, SendResolution::Delivered);

    assert!(matches!(refused(&w, command), Refusal::InvalidCommand(_)));
}

#[test]
fn d8_cancel_while_sending_revokes_the_claim_and_stops_the_worker() {
    let w = sending();

    let c = change(&w, cancel(&w));

    assert!(c.effects.contains(&Effect::RevokeClaim { request: FIRST }));
    assert!(c.effects.contains(&Effect::StopWorker {
        attempt: attempt(&w)
    }));
}

#[test]
fn d9_child_block_is_released_only_by_the_dependency() {
    let w = running();
    let w = go(&w, run_end(&w, ok(vec![child(DependencyState::Pending)])));
    let dependency = Dependency::Child("k".to_owned());
    let close = Command::CloseBlock {
        kind: BlockKind::ChildGoal,
        reference: Some(BlockRef::Dependency(dependency.clone())),
    };
    assert!(matches!(refused(&w, close), Refusal::InvalidCommand(_)));

    let ended = go(
        &w,
        Command::DependencyEnded {
            dependency,
            failed: true,
        },
    );

    assert!(ended.has_block(BlockKind::OwnerDecision));
    assert!(ended.waits.is_empty());
}

#[test]
fn d10_admit_of_an_admitted_goal_is_refused() {
    let command = Command::Admit {
        chosen: None,
        instruction: "again".to_owned(),
        observed: None,
        blocks: Vec::new(),
    };

    assert!(matches!(
        refused(&running(), command),
        Refusal::InvalidCommand(_)
    ));
}

#[test]
fn d11_owner_retry_with_an_old_revision_is_refused() {
    let w = open(&queued(), BlockKind::RunFailed, None);

    let command = Command::Retry {
        revision: w.revision - 1,
        grant_present: true,
    };

    assert_eq!(refused(&w, command), Refusal::Stale);
}

#[test]
fn d12_claim_that_was_never_typed_keeps_the_lane_queued() {
    assert_eq!(sending().lane.status, LaneStatus::Queued);
    assert_eq!(running().lane.status, LaneStatus::Working);
}

#[test]
fn a_run_end_is_not_refused_for_a_steer_made_after_it_started() {
    let w = steering();
    let start = Attempt {
        request: FIRST,
        generation: 1,
        run_id: "r1".to_owned(),
    };

    let command = Command::RunEnded {
        attempt: start,
        outcome: ok(Vec::new()),
        usage: None,
    };

    assert_eq!(go(&w, command).phase, Phase::Queued);
}

#[test]
fn steer_supersedes_the_started_dispatch_then_claims_the_correction_on_the_same_run() {
    let w = correct(&running(), "c1");
    let corrected = w.ready().expect("ready").request;

    let c = change(&w, STEER);

    assert!(matches!(
        c.effects.as_slice(),
        [
            Effect::CloseDispatch { request: FIRST, .. },
            Effect::ClaimDispatch { request, earlier, .. },
            Effect::JoinRun { .. },
            ..
        ] if *request == corrected && *earlier == [FIRST]
    ));
}

#[test]
fn a_correction_never_confirmed_is_carried_with_a_second_one() {
    let w = correct(&steering(), "c2");
    let claimed = w.attempt().expect("claimed").request;
    let waiting = w.ready().expect("second").request;

    let c = change(&w, run_end(&w, ok(Vec::new())));

    assert_eq!(c.next.phase, Phase::Queued);
    assert_eq!(
        composed(&c),
        vec![TextSource::Dispatch(claimed), TextSource::Dispatch(waiting)]
    );
}

#[test]
fn resend_carries_the_undelivered_instruction_and_the_queued_correction() {
    let w = sending();
    let w = correct(&go(&w, send_unknown(&w)), "c1");
    let waiting = w.ready().expect("correction").request;

    let c = change(&w, resolve(&w, SendResolution::Resend));

    assert_eq!(composed(&c), vec![of(1, 1), TextSource::Dispatch(waiting)]);
    assert_eq!(c.next.generation, 2);
}

#[test]
fn run_end_records_usage_and_one_wait_for_each_dependency_asked() {
    let w = running();
    let event =
        WaitRequest::Dependency(Dependency::Event("e".to_owned()), DependencyState::Pending);
    let waits = vec![
        child(DependencyState::Pending),
        child(DependencyState::Pending),
        event,
    ];

    let c = change(&w, run_end(&w, ok(waits)));

    assert!(c.effects.contains(&Effect::RecordUsage {
        request: FIRST,
        tokens: Some(7)
    }));
    assert_eq!(c.next.waits.len(), 3);
    assert_eq!(c.next.blocks.len(), 2);
}

#[test]
fn a_dependency_that_already_ended_is_settled_at_once() {
    let w = running();

    let c = change(&w, run_end(&w, ok(vec![child(DependencyState::Finished)])));

    assert!(c.effects.contains(&Effect::SettleWait {
        id: 1,
        failed: false
    }));
    assert!(c.next.blocks.is_empty());
}

#[test]
fn approving_a_plan_releases_the_same_hold_on_its_open_parts() {
    let mut plan = Work::new("g");
    plan.parts = vec!["p1".to_owned()];
    let code = BlockRef::Code("BUDGET".to_owned());
    let w = admit_with(
        &plan,
        false,
        vec![(BlockKind::OwnerDecision, Some(code.clone()))],
    );

    let c = change(
        &w,
        Command::Approve {
            revision: w.revision,
            grant_present: true,
        },
    );

    assert!(c.effects.contains(&Effect::ReleasePartHold {
        goal_id: "p1".to_owned(),
        reference: Some(code),
    }));
}

#[test]
fn approve_leaves_an_unmapped_host_and_refuses_when_only_that_is_open() {
    let w = admit_with(
        &Work::new("g"),
        false,
        vec![(BlockKind::OwnerDecision, Some(BlockRef::RemoteHostUnmapped))],
    );
    let approve = |w: &Work| Command::Approve {
        revision: w.revision,
        grant_present: true,
    };
    assert_eq!(refused(&w, approve(&w)), Refusal::NotApprovable);

    let w = open(
        &w,
        BlockKind::OwnerDecision,
        Some(BlockRef::Code("OTHER".to_owned())),
    );

    let approved = go(&w, approve(&w));
    assert_eq!(approved.blocks.len(), 1);
    assert_eq!(
        approved.blocks[0].reference,
        Some(BlockRef::RemoteHostUnmapped)
    );
}

#[test]
fn a_handed_over_session_is_bound_and_unbound_when_work_returns_to_the_queue() {
    let w = admit_with(&Work::new("g"), true, Vec::new());
    assert!(w.is_observed() && w.dispatches.is_empty());
    let w = correct(&w, "c1");

    let c = change(
        &w,
        Command::ObservedEnded {
            request: FIRST,
            generation: 1,
            pane_gone: false,
        },
    );

    assert_eq!(c.next.phase, Phase::Queued);
    assert!(c.effects.contains(&Effect::Unbind));
}

#[test]
fn notice_key_is_unique_across_retries() {
    let first = change(
        &queued(),
        Command::OpenBlock {
            kind: BlockKind::RunFailed,
            reference: None,
            detail: None,
        },
    );
    let w = go(
        &first.next,
        Command::Retry {
            revision: first.next.revision,
            grant_present: true,
        },
    );
    let second = change(
        &w,
        Command::OpenBlock {
            kind: BlockKind::RunFailed,
            reference: None,
            detail: None,
        },
    );

    let key = |c: &Change| {
        c.effects
            .iter()
            .find_map(|e| match e {
                Effect::Notice(n) => Some(n.key.clone()),
                _ => None,
            })
            .expect("notice")
    };
    assert_ne!(key(&first), key(&second));
}

#[test]
fn a_correction_while_running_queues_it_with_its_text() {
    let c = change(
        &running(),
        Command::Correct {
            revision: 1,
            text: "fix it".to_owned(),
        },
    );

    assert_eq!(composed(&c), vec![TextSource::New("fix it".to_owned())]);
    assert_eq!(c.next.ready().map(|d| d.request.revision), Some(2));
}

#[test]
fn a_failed_check_queues_one_dispatch_with_the_correction() {
    let c = change(
        &checking(),
        Command::CheckFailed {
            request_revision: 1,
            correction: "add test".to_owned(),
        },
    );

    assert_eq!(composed(&c), vec![TextSource::New("add test".to_owned())]);
    assert_eq!(c.next.dispatches.len(), 1);
}

#[test]
fn queued_work_without_any_instruction_opens_nothing_to_send() {
    let mut converted = Work::new("g");
    converted.revision = 1;
    converted.request_revision = 1;

    let w = open(&converted, BlockKind::HostUnreachable, None);

    assert!(w
        .blocks
        .iter()
        .any(|b| b.reference == Some(BlockRef::NothingToSend)));
}

#[test]
fn finish_refuses_before_the_objection_window_is_due() {
    let w = go(
        &checking(),
        Command::CheckPassed {
            request_revision: 1,
            evidence_id: "ev".to_owned(),
        },
    );
    let finish = Command::Finish {
        request_revision: 1,
    };

    assert!(matches!(
        at(&w, finish.clone(), NOW + 1_000),
        Err(Refusal::InvalidCommand(_))
    ));
    assert_eq!(
        at(&w, finish, NOW + 300_000).expect("due").next.phase,
        Phase::Done
    );
}

#[test]
fn run_failed_opens_only_in_queued_and_a_pause_is_not_closed_directly() {
    let w = running();
    let failed = Command::OpenBlock {
        kind: BlockKind::RunFailed,
        reference: None,
        detail: None,
    };
    assert_eq!(refused(&w, failed), Refusal::InvalidPhase(Phase::Running));

    let paused = go(&w, pause(&w));

    let close = Command::CloseBlock {
        kind: BlockKind::OwnerPause,
        reference: None,
    };
    assert!(matches!(
        refused(&paused, close),
        Refusal::InvalidCommand(_)
    ));
}

#[test]
fn pause_in_sending_revokes_the_claim() {
    let w = sending();

    let c = change(&w, pause(&w));

    assert!(c.effects.contains(&Effect::RevokeClaim { request: FIRST }));
}

#[test]
fn clock_retry_counts_across_reopens_and_refuses_early_or_a_fourth() {
    let setup = Command::OpenBlock {
        kind: BlockKind::SetupMissing,
        reference: None,
        detail: None,
    };
    let mut w = queued();
    for count in 1..=3 {
        w = go(&w, setup.clone());
        assert_eq!(refused(&w, Command::ClockRetry), Refusal::NotRetryable);
        w = at(&w, Command::ClockRetry, NOW + 60_000).expect("due").next;
        assert_eq!(w.setup_retries, count);
    }
    let w = go(&w, setup);

    assert_eq!(
        at(&w, Command::ClockRetry, NOW + 60_000),
        Err(Refusal::NotRetryable)
    );
}

#[test]
fn an_answer_needs_a_live_question_from_that_request() {
    let w = running();
    let blocked = go(&w, run_end(&w, ok(vec![WaitRequest::WorkerBlocked])));

    let command = Command::Answer {
        revision: blocked.revision,
        request: FIRST,
        text: "yes".to_owned(),
    };

    assert!(matches!(
        refused(&blocked, command),
        Refusal::InvalidCommand(_)
    ));
}

#[test]
fn a_refused_send_backs_off_and_claim_respects_it() {
    let w = sending();
    let mut wrong = attempt(&w);
    wrong.run_id = "other".to_owned();
    let stale = Command::NotSent {
        attempt: wrong,
        reason: NotSentReason::Refused,
    };
    assert_eq!(refused(&w, stale), Refusal::Stale);

    let w = go(
        &w,
        Command::NotSent {
            attempt: attempt(&w),
            reason: NotSentReason::Refused,
        },
    );

    assert_eq!(w.retry_not_before_ms, Some(NOW + 90_000));
    let claim = Command::Claim {
        run_id: "r2".to_owned(),
        harness_id: "omo".to_owned(),
        account_id: String::new(),
    };
    assert_eq!(at(&w, claim, NOW + 10_000), Err(Refusal::Blocked));
}

#[test]
fn a_run_a_provider_limit_stopped_waits_for_the_reset_and_counts_as_no_failed_try() {
    let w = running();
    let limited = RunOutcome::Limited {
        failure: failure(),
        retry_at_ms: NOW + 90_000,
    };
    let w = go(&w, run_end(&w, limited));
    assert_eq!((w.phase, w.refusals), (Phase::Queued, 0));
    assert!(w.blocks.is_empty());
    let claim = || Command::Claim {
        run_id: "r2".to_owned(),
        harness_id: "omo".to_owned(),
        account_id: String::new(),
    };
    assert_eq!(at(&w, claim(), NOW + 89_999), Err(Refusal::Blocked));
    assert!(at(&w, claim(), NOW + 90_000).is_ok());
}

#[test]
fn an_interrupted_run_closes_the_open_steer_question() {
    let w = steering();
    let w = go(&w, steer_unknown(&w));

    let w = go(&w, run_end(&w, interrupted()));

    assert!(!w.has_block(BlockKind::UnknownSend));
}

#[test]
fn delivered_in_checking_settles_the_uncertain_dispatch_once() {
    let w = steering();
    let w = go(&w, steer_unknown(&w));
    let w = go(&w, run_end(&w, ok(Vec::new())));
    assert_eq!(w.phase, Phase::Checking);

    let c = change(&w, resolve(&w, SendResolution::Delivered));

    assert_eq!(
        c.effects
            .iter()
            .filter(|e| matches!(e, Effect::CloseDispatch { .. }))
            .count(),
        1
    );
    assert!(!c.effects.iter().any(|e| matches!(e, Effect::EndRun { .. })));
}

#[test]
fn cancel_closes_dispatches_and_waits_and_tells_the_parent_only_when_it_stays() {
    let mut part = Work::new("g");
    part.parent = Some("plan".to_owned());
    let w = admit_with(&part, false, Vec::new());
    let w = open(
        &w,
        BlockKind::ChildGoal,
        Some(BlockRef::Dependency(Dependency::Child("k".to_owned()))),
    );

    let with_parent = change(
        &w,
        Command::Cancel {
            revision: w.revision,
            cause: ferryx_hub_work::CancelCause::Owner,
            cancelled_with: vec!["plan".to_owned()],
        },
    );
    let alone = change(&w, cancel(&w));

    let tells = |c: &Change| {
        c.effects
            .iter()
            .any(|e| matches!(e, Effect::GoalEnded { except, .. } if except.is_empty()))
    };
    assert!(!tells(&with_parent) && tells(&alone));
    assert!(alone.next.dispatches.is_empty() && alone.next.waits.is_empty());
}

fn send_unknown(w: &Work) -> Command {
    Command::SendUnknown {
        attempt: attempt(w),
        code: "CLAIM_UNCONFIRMED_AT_RESTART".to_owned(),
    }
}

fn steer_unknown(w: &Work) -> Command {
    Command::SteerUnknown {
        attempt: attempt(w),
        code: "STEER_UNCONFIRMED".to_owned(),
    }
}

fn failure() -> RunFailure {
    RunFailure {
        code: "HOST_CODE".to_owned(),
        text: "host text".to_owned(),
    }
}

fn interrupted() -> RunOutcome {
    RunOutcome::Interrupted { failure: failure() }
}

fn unknown() -> RunOutcome {
    RunOutcome::Unknown {
        code: "PTY_RUN_LOST".to_owned(),
    }
}

fn stops_and_revokes(change: &Change) -> bool {
    let has = |pick: fn(&Effect) -> bool| change.effects.iter().any(pick);
    has(|e| matches!(e, Effect::StopWorker { .. }))
        && has(|e| matches!(e, Effect::RevokeClaim { .. }))
}

#[test]
fn v1_resend_stops_a_worker_that_may_have_been_typed_to() {
    let from_sending = sending();
    let from_sending = go(&from_sending, send_unknown(&from_sending));
    let resent = change(
        &from_sending,
        resolve(&from_sending, SendResolution::Resend),
    );
    assert!(stops_and_revokes(&resent), "{:?}", resent.effects);

    let lost = running();
    let ended = change(&lost, run_end(&lost, unknown()));
    assert!(
        ended
            .effects
            .iter()
            .any(|e| matches!(e, Effect::Explain { detail, .. } if detail == "PTY_RUN_LOST")),
        "{:?}",
        ended.effects
    );
    let lost = go(&lost, run_end(&lost, unknown()));
    let resent = change(&lost, resolve(&lost, SendResolution::Resend));
    assert!(stops_and_revokes(&resent), "{:?}", resent.effects);
}

#[test]
fn v2_an_end_learned_at_run_end_closes_the_wait_that_was_open() {
    let k = Dependency::Child("k".to_owned());
    let w = open(
        &running(),
        BlockKind::ChildGoal,
        Some(BlockRef::Dependency(k.clone())),
    );

    let w = go(
        &w,
        run_end(
            &w,
            ok(vec![WaitRequest::Dependency(k, DependencyState::Finished)]),
        ),
    );

    assert!(w.blocks.is_empty() && w.waits.is_empty(), "{w:?}");
}

#[test]
fn v3_the_next_instruction_carries_everything_the_run_was_given() {
    let w = steering();
    let w = go(
        &w,
        Command::Steered {
            attempt: attempt(&w),
        },
    );
    let w = go(&correct(&w, "c2"), STEER);

    let c = change(
        &w,
        Command::SteerRefused {
            attempt: attempt(&w),
        },
    );

    assert_eq!(composed(&c), vec![of(1, 1), of(1, 2), of(1, 3)]);
}

fn checking_held_by(kind: BlockKind) -> Work {
    open(&checking(), kind, None)
}

#[test]
fn v4_a_retry_in_checking_runs_the_work_again() {
    for kind in [BlockKind::SetupMissing, BlockKind::LimitReached] {
        let w = checking_held_by(kind);

        let w = go(
            &w,
            Command::Retry {
                revision: w.revision,
                grant_present: true,
            },
        );

        assert_eq!(
            (w.phase, w.ready().is_some()),
            (Phase::Queued, true),
            "{kind:?}"
        );
    }
    let w = checking_held_by(BlockKind::SetupMissing);

    let c = at(&w, Command::ClockRetry, NOW + 60_000).expect("the clock retries in checking too");

    assert_eq!(c.next.phase, Phase::Queued);
}

#[test]
fn v5_approve_releases_only_the_plan_hold_in_the_parts() {
    let mut plan = Work::new("g");
    plan.parts = vec!["p1".to_owned()];
    let code = Some(BlockRef::Code("PLAN".to_owned()));
    let w = admit_with(&plan, false, vec![(BlockKind::OwnerDecision, code)]);
    let w = open(&w, BlockKind::RunFailed, None);
    let w = open(&w, BlockKind::GrantMissing, None);

    let c = change(
        &w,
        Command::Approve {
            revision: w.revision,
            grant_present: true,
        },
    );

    let released = c
        .effects
        .iter()
        .filter(|e| matches!(e, Effect::ReleasePartHold { .. }))
        .count();
    assert_eq!(released, 1, "{:?}", c.effects);
}

#[test]
fn v6_a_passed_check_leaves_the_window_as_the_only_clock() {
    let w = go(
        &checking(),
        Command::CheckPassed {
            request_revision: 1,
            evidence_id: "ev".to_owned(),
        },
    );

    assert_eq!(w.phase_deadline_ms, None);
    assert!(matches!(
        at(
            &w,
            Command::OpenBlock {
                kind: BlockKind::CheckerUnavailable,
                reference: None,
                detail: None,
            },
            NOW
        ),
        Err(Refusal::InvalidCommand(_))
    ));
}

/// The position of the first effect the predicate picks.
fn position(change: &Change, pick: impl Fn(&Effect) -> bool) -> usize {
    change.effects.iter().position(pick).expect("the effect")
}

#[test]
fn s1_every_owner_block_carries_its_notice_key_and_his_pause_sends_none() {
    let w = running();

    let c = change(&w, pause(&w));

    let key = c.effects.iter().find_map(|e| match e {
        Effect::OpenBlock(b) => b.notice_key.clone(),
        _ => None,
    });
    assert_eq!(key, Some(format!("g:{}:1", c.next.revision)));
    assert!(!c.effects.iter().any(|e| matches!(e, Effect::Notice(_))));
}

#[test]
fn s2_s3_s4_the_dispatch_and_run_rows_get_what_their_checks_need() {
    let claimed = change(
        &queued(),
        Command::Claim {
            run_id: "r1".to_owned(),
            harness_id: "omo".to_owned(),
            account_id: "acct".to_owned(),
        },
    );
    assert!(claimed.effects.contains(&Effect::OpenRun {
        run_id: "r1".to_owned(),
        request: FIRST,
        harness_id: "omo".to_owned(),
        account_id: "acct".to_owned(),
        attempt: 1,
    }));

    let w = claimed.next;
    let c = change(
        &w,
        Command::Started {
            attempt: attempt(&w),
            session: "s".to_owned(),
        },
    );
    let bound = position(&c, |e| matches!(e, Effect::Bind(_)));
    let started = position(&c, |e| {
        *e == Effect::SetDispatch {
            request: FIRST,
            to: DispatchMark::Started {
                run_id: "r1".to_owned(),
                session: "s".to_owned(),
            },
        }
    });
    assert!(bound < started);

    let c = change(&w, send_unknown(&w));
    assert!(c.effects.contains(&Effect::SetDispatch {
        request: FIRST,
        to: DispatchMark::Uncertain {
            code: "CLAIM_UNCONFIRMED_AT_RESTART".to_owned()
        },
    }));
}

#[test]
fn s5_a_run_nobody_saw_end_well_is_a_stopped_row_with_a_code() {
    let rows = [
        RunEnd::Interrupted(None),
        RunEnd::Unknown,
        RunEnd::Failed(failure()),
    ]
    .map(|end| {
        let (state, failure) = end.row();
        (state.as_str(), failure.map(|f| f.code))
    });

    assert_eq!(
        rows,
        [
            ("stopped", Some("RUN_INTERRUPTED".to_owned())),
            ("stopped", Some("RUN_UNOBSERVED".to_owned())),
            ("failed", Some("HOST_CODE".to_owned())),
        ]
    );
}

#[test]
fn s6_delivery_without_a_known_worker_is_refused_and_with_one_names_it() {
    let w = sending();
    let w = go(&w, send_unknown(&w));
    assert_eq!(
        refused(&w, resolve(&w, SendResolution::Delivered)),
        Refusal::NoWorkerSession
    );

    let w = running();
    let w = go(&w, run_end(&w, unknown()));
    let c = change(&w, resolve(&w, SendResolution::Delivered));
    assert!(c.effects.contains(&Effect::CloseDispatch {
        request: FIRST,
        end: DispatchEnd::Settled {
            run_id: "r1".to_owned(),
            session: "s".to_owned(),
        },
    }));
}

#[test]
fn s7_a_part_releases_the_plan_hold_and_nothing_else() {
    let code = Some(BlockRef::Code("PLAN".to_owned()));
    let w = admit_with(
        &Work::new("g"),
        false,
        vec![(BlockKind::OwnerDecision, code.clone())],
    );
    let w = open(&w, BlockKind::RunFailed, None);

    let part = go(&w, Command::ReleasePartHold { reference: code });

    assert!(!part.has_block(BlockKind::OwnerDecision) && part.has_block(BlockKind::RunFailed));
    let again = change(&queued(), Command::ReleasePartHold { reference: None });
    assert!(again.effects.is_empty());
}

#[test]
fn s8_the_lane_effect_carries_the_window_and_the_close() {
    let w = checking();
    let c = change(
        &w,
        Command::CheckPassed {
            request_revision: 1,
            evidence_id: "ev".to_owned(),
        },
    );
    let claim = c.next.lane.claim.clone().expect("a claim");
    assert_eq!(
        (claim.evidence_id.as_str(), claim.objection_until_ms),
        ("ev", NOW + 300_000)
    );

    let done = at(
        &c.next,
        Command::Finish {
            request_revision: 1,
        },
        NOW + 300_000,
    )
    .expect("due");
    let close = done.next.lane.close.expect("a close intent");
    assert_eq!(
        (close.evidence_id.as_str(), close.close_at_ms),
        ("ev", NOW + 300_000)
    );
}

#[test]
fn s9_an_ended_goal_is_announced_to_whoever_waits() {
    let ended = |parent: Option<&str>, parent_cancelling: bool| {
        let mut work = Work::new("g");
        work.parent = parent.map(str::to_owned);
        let w = admit_with(&work, false, Vec::new());
        let c = change(
            &w,
            Command::Cancel {
                revision: w.revision,
                cause: ferryx_hub_work::CancelCause::Owner,
                cancelled_with: if parent_cancelling {
                    vec!["plan".to_owned()]
                } else {
                    Vec::new()
                },
            },
        );
        c.effects
            .into_iter()
            .find(|e| matches!(e, Effect::GoalEnded { .. }))
    };

    let heard = |except: &[&str]| {
        Some(Effect::GoalEnded {
            failed: true,
            except: except.iter().map(|g| (*g).to_owned()).collect(),
        })
    };
    assert_eq!(ended(None, false), heard(&[]));
    assert_eq!(ended(Some("plan"), false), heard(&[]));
    assert_eq!(ended(Some("plan"), true), heard(&["plan"]));
}

#[test]
fn a_plan_part_is_done_as_soon_as_its_check_passes() {
    let mut part = Work::new("g");
    part.parent = Some("plan".to_owned());
    let w = claim(&admit_with(&part, false, Vec::new()), "r1");
    let w = started(&w);
    let w = go(&w, run_end(&w, ok(Vec::new())));

    let w = go(
        &w,
        Command::CheckPassed {
            request_revision: 1,
            evidence_id: "ev".to_owned(),
        },
    );

    assert_eq!(w.phase, Phase::Done);
}

#[test]
fn a_vanished_pane_asks_the_owner_before_its_work_is_checked() {
    let w = admit_with(&Work::new("g"), true, Vec::new());
    let request = w.binding.as_ref().expect("bound").request;

    let w = go(
        &w,
        Command::ObservedEnded {
            request,
            generation: w.generation,
            pane_gone: true,
        },
    );

    assert_eq!(w.phase, Phase::Checking);
    assert_eq!(
        w.blocks.first().and_then(|b| b.reference.clone()),
        Some(BlockRef::ObservedEnded)
    );
}

#[test]
fn b1_delivery_never_names_the_session_of_an_earlier_run() {
    let mut work = queued();
    work.max_rework = 1;
    let w = started(&claim(&work, "r1"));
    let w = go(&w, run_end(&w, ok(Vec::new())));
    let w = go(
        &w,
        Command::CheckFailed {
            request_revision: w.request_revision,
            correction: "fix".to_owned(),
        },
    );
    let w = claim(&w, "r2");
    let w = go(&w, send_unknown(&w));

    assert_eq!(
        refused(&w, resolve(&w, SendResolution::Delivered)),
        Refusal::NoWorkerSession
    );
}

#[test]
fn m1_a_plan_approval_never_releases_a_parts_own_failed_dependency() {
    let mut plan = Work::new("g");
    plan.parts = vec!["p1".to_owned()];
    let code = Some(BlockRef::Code("PLAN".to_owned()));
    let w = admit_with(&plan, false, vec![(BlockKind::OwnerDecision, code.clone())]);
    let w = open(
        &w,
        BlockKind::OwnerDecision,
        Some(BlockRef::DependencyFailed(None)),
    );

    let c = change(
        &w,
        Command::Approve {
            revision: w.revision,
            grant_present: true,
        },
    );

    let released: Vec<&Effect> = c
        .effects
        .iter()
        .filter(|e| matches!(e, Effect::ReleasePartHold { .. }))
        .collect();
    assert_eq!(
        released,
        [&Effect::ReleasePartHold {
            goal_id: "p1".to_owned(),
            reference: code,
        }]
    );
    let part = open(
        &queued(),
        BlockKind::OwnerDecision,
        Some(BlockRef::DependencyFailed(None)),
    );
    assert_eq!(
        refused(
            &part,
            Command::ReleasePartHold {
                reference: Some(BlockRef::DependencyFailed(None))
            }
        ),
        Refusal::NotApprovable
    );
}

#[test]
fn m2_cancelling_a_plan_tells_none_of_the_goals_cancelled_with_it() {
    let ended = |work: &Work, cancelled_with: Vec<String>| {
        let c = change(
            work,
            Command::Cancel {
                revision: work.revision,
                cause: ferryx_hub_work::CancelCause::Owner,
                cancelled_with,
            },
        );
        let except = c.effects.iter().find_map(|e| match e {
            Effect::GoalEnded { except, .. } => Some(except.clone()),
            _ => None,
        });
        except.expect("an end")
    };
    let mut plan = Work::new("P");
    plan.parts = vec!["A".to_owned(), "B".to_owned()];
    let plan = admit_with(&plan, false, Vec::new());
    assert_eq!(ended(&plan, Vec::new()), ["A", "B"]);

    let mut part = Work::new("A");
    part.parent = Some("P".to_owned());
    let part = admit_with(&part, false, Vec::new());
    let with = vec!["P".to_owned(), "B".to_owned()];
    assert_eq!(ended(&part, with.clone()), with);
}

#[test]
fn m3_the_run_row_gets_the_hosts_failure() {
    let outcomes = [
        RunOutcome::Failed {
            no_harness_left: false,
            failure: failure(),
        },
        interrupted(),
    ];
    for outcome in outcomes {
        let w = running();
        let c = change(&w, run_end(&w, outcome));
        let row = c.effects.iter().find_map(|e| match e {
            Effect::EndRun { end, .. } => end.row().1,
            _ => None,
        });
        assert_eq!(row, Some(failure()));
    }
}

#[test]
fn m5_a_claim_the_hub_revoked_is_not_a_refusal() {
    let w = sending();
    let w = go(&w, pause(&w));

    let after = go(
        &w,
        Command::NotSent {
            attempt: attempt(&w),
            reason: NotSentReason::Revoked,
        },
    );

    assert_eq!(after.refusals, 0);
    assert_eq!(after.retry_not_before_ms, None);
}

/// Every command that closes blocks against every shape of block, per its contract row.
#[test]
fn m4_each_command_closes_only_the_blocks_its_contract_row_names() {
    let request = BlockRef::Request(FIRST);
    let child = Dependency::Child("c".to_owned());
    let event = Dependency::Event("e".to_owned());
    let code = BlockRef::Code("PLAN".to_owned());
    use BlockKind as K;
    let shapes: Vec<(K, Option<BlockRef>)> = vec![
        (K::OwnerPause, None),
        (K::CeilingPause, None),
        (K::UnknownSend, None),
        (K::OwnerDecision, Some(code.clone())),
        (K::OwnerDecision, Some(BlockRef::NothingToSend)),
        (K::OwnerDecision, Some(BlockRef::RemoteHostUnmapped)),
        (K::OwnerDecision, Some(BlockRef::DependencyFailed(None))),
        (K::OwnerDecision, Some(BlockRef::ObservedEnded)),
        (K::WorkerQuestion, Some(request.clone())),
        (K::WorkerQuestion, None),
        (K::LimitReached, None),
        (K::GrantMissing, None),
        (K::RunFailed, None),
        (K::SetupMissing, None),
        (K::HostUnreachable, None),
        (K::Capacity, None),
        (K::ChildGoal, Some(BlockRef::Dependency(child.clone()))),
        (K::ExternalEvent, Some(BlockRef::Dependency(event))),
        (K::CheckerUnavailable, None),
        (K::ObjectionWindow, None),
    ];
    let approvable = |k: K, r: &Option<BlockRef>| match k {
        K::OwnerDecision => !matches!(
            r,
            Some(BlockRef::RemoteHostUnmapped | BlockRef::NothingToSend)
        ),
        K::GrantMissing | K::RunFailed => true,
        _ => false,
    };
    type Closes<'a> = Box<dyn Fn(K, &Option<BlockRef>) -> bool + 'a>;
    type Row<'a> = (&'a str, Work, Command, Closes<'a>);
    let send = sending();
    let run = running();
    let check = checking();
    let queue = queued();
    let lost = go(&send, send_unknown(&send));
    let rows: Vec<Row> = vec![
        (
            "NotSent",
            send.clone(),
            Command::NotSent {
                attempt: attempt(&send),
                reason: NotSentReason::Refused,
            },
            Box::new(|k, _| k == K::UnknownSend),
        ),
        (
            "Started",
            send.clone(),
            Command::Started {
                attempt: attempt(&send),
                session: "s".to_owned(),
            },
            Box::new(|k, _| k == K::UnknownSend),
        ),
        (
            "Correct",
            check.clone(),
            Command::Correct {
                revision: check.revision,
                text: "c".to_owned(),
            },
            Box::new(|k, r| match k {
                K::CheckerUnavailable | K::ObjectionWindow => true,
                K::WorkerQuestion => r.is_none(),
                K::OwnerDecision => *r == Some(BlockRef::NothingToSend),
                _ => false,
            }),
        ),
        (
            "Resume",
            queue.clone(),
            Command::Resume {
                revision: queue.revision,
            },
            Box::new(|k, _| matches!(k, K::OwnerPause | K::CeilingPause)),
        ),
        (
            "Retry",
            queue.clone(),
            Command::Retry {
                revision: queue.revision,
                grant_present: true,
            },
            Box::new(|k, _| {
                matches!(
                    k,
                    K::RunFailed
                        | K::SetupMissing
                        | K::LimitReached
                        | K::CheckerUnavailable
                        | K::GrantMissing
                )
            }),
        ),
        (
            "ClockRetry",
            queue.clone(),
            Command::ClockRetry,
            Box::new(|k, _| k == K::SetupMissing),
        ),
        (
            "Approve",
            queue.clone(),
            Command::Approve {
                revision: queue.revision,
                grant_present: true,
            },
            Box::new(approvable),
        ),
        (
            "ReleasePartHold",
            queue.clone(),
            Command::ReleasePartHold {
                reference: Some(code.clone()),
            },
            Box::new(|_, r| *r == Some(code.clone())),
        ),
        (
            "Answer",
            run.clone(),
            Command::Answer {
                revision: run.revision,
                request: FIRST,
                text: "yes".to_owned(),
            },
            Box::new(|_, r| *r == Some(request.clone())),
        ),
        (
            "ResolveSend resend",
            lost.clone(),
            resolve(&lost, SendResolution::Resend),
            Box::new(|k, _| matches!(k, K::UnknownSend | K::CheckerUnavailable)),
        ),
        (
            "Cancel",
            queue.clone(),
            cancel(&queue),
            Box::new(|_, _| true),
        ),
        (
            "CheckPassed",
            check.clone(),
            Command::CheckPassed {
                request_revision: check.request_revision,
                evidence_id: "ev".to_owned(),
            },
            Box::new(|k, _| k == K::CheckerUnavailable),
        ),
        (
            "CheckFailed",
            check.clone(),
            Command::CheckFailed {
                request_revision: check.request_revision,
                correction: "fix".to_owned(),
            },
            Box::new(|k, _| matches!(k, K::CheckerUnavailable | K::ObjectionWindow)),
        ),
        (
            "RunEnded ok",
            run.clone(),
            run_end(&run, ok(Vec::new())),
            Box::new(|_, r| *r == Some(request.clone())),
        ),
        (
            "RunEnded interrupted",
            run.clone(),
            run_end(&run, interrupted()),
            Box::new(|k, r| k == K::UnknownSend || *r == Some(request.clone())),
        ),
        (
            "DependencyEnded",
            run.clone(),
            Command::DependencyEnded {
                dependency: child.clone(),
                failed: false,
            },
            Box::new(|k, _| k == K::ChildGoal),
        ),
    ];

    for (name, base, command, closes) in &rows {
        for (kind, reference) in &shapes {
            // Only a running work has a worker that can be asking.
            if *reference == Some(request.clone()) && base.phase != Phase::Running {
                continue;
            }
            let mut w = base.clone();
            // A send in doubt is its dispatch too, which the base of that row has.
            if *kind != K::UnknownSend || !w.has_block(K::UnknownSend) {
                w.blocks.push(Block {
                    id: 900,
                    kind: *kind,
                    reference: reference.clone(),
                    opened_at_ms: NOW,
                    escalate_at_ms: Some(NOW),
                    told_at_ms: None,
                    reminded: false,
                    notice_key: None,
                });
            }
            let id = w
                .blocks
                .iter()
                .find(|b| b.kind == *kind && b.reference == *reference)
                .expect("the block")
                .id;
            let expected = closes(*kind, reference);
            match at(&w, command.clone(), NOW) {
                Ok(c) => assert_eq!(
                    c.effects.contains(&Effect::CloseBlock { id }),
                    expected,
                    "{name}: {kind:?} {reference:?}"
                ),
                Err(refusal) => assert!(
                    !expected,
                    "{name} refused {refusal:?} and should close {kind:?} {reference:?}"
                ),
            }
        }
    }
}

#[test]
fn a_check_left_without_its_window_or_last_block_is_timed_again() {
    let later = NOW + 7_200_000;
    let passed = go(
        &checking(),
        Command::CheckPassed {
            request_revision: 1,
            evidence_id: "ev".to_owned(),
        },
    );
    let decision = Command::OpenBlock {
        kind: BlockKind::OwnerDecision,
        reference: None,
        detail: None,
    };

    let w = at(&passed, decision, later).expect("held").next;

    assert_eq!(w.phase_deadline_ms, Some(later + 3_600_000));
    let child = Dependency::Child("c".to_owned());
    let w = running();
    let wait = WaitRequest::Dependency(child.clone(), DependencyState::Pending);
    let w = go(&w, run_end(&w, ok(vec![wait])));
    let ended = Command::DependencyEnded {
        dependency: child,
        failed: false,
    };

    let w = at(&w, ended, later).expect("released").next;

    assert_eq!(w.phase_deadline_ms, Some(later + 3_600_000));
}

#[test]
fn a_send_that_arrives_ends_the_run_of_refusals_only() {
    let first = sending();
    let mut w = go(
        &first,
        Command::NotSent {
            attempt: attempt(&first),
            reason: NotSentReason::Refused,
        },
    );
    (w.rework, w.setup_retries) = (2, 1);
    let claim = Command::Claim {
        run_id: "r2".to_owned(),
        harness_id: "omo".to_owned(),
        account_id: String::new(),
    };
    let w = at(&w, claim, NOW + 90_000).expect("claimed").next;

    let w = started(&w);

    assert_eq!((w.refusals, w.rework, w.setup_retries), (0, 2, 1));
}
