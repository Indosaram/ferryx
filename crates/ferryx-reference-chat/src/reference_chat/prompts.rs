use std::collections::{HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

use futures_util::future::BoxFuture;

use ferryx_foundation::scoped_contracts::{
    DeliveryReceipt, DeliveryStage, ScopeError, ScopeErrorCode,
};

use super::input::{
    answer_record_key, reference_fingerprint, shape_reference_submit, Claim,
    ReferenceDraftGateOutcome, ReferenceInputClock, ReferenceInputOutcome, ReferenceInputQueue,
    ReferenceInputRecords, ReferenceInputWriter, RefusalCode, SettleOnDrop,
    REFERENCE_CALLER_GONE_MESSAGE, REFERENCE_REQUEST_CONFLICT_MESSAGE,
    REFERENCE_REQUEST_IN_FLIGHT_MESSAGE,
};
use super::prompt_omo::{
    omo_input_open, omo_runtime_agent, OmoResponder, REFERENCE_OMO_OPEN_FORM_KEY,
};
use super::prompt_pi::{parse_pi_prompt_after_moves, pi_prompt_content_id};
use super::types::{
    reference_draft_key, ReferenceKeyStep, ReferencePrompt, ReferencePromptAnswerPayload,
    ReferenceScreenSnapshot, ReferenceTargetRef, REFERENCE_OUTCOME_UNKNOWN_CODE,
};

pub use ferryx_remote_chat::prompts_core::*;

/// What the durable journal says about the asking a whole-screen read found.
enum RetainedOccurrence {
    /// No open row names this card on this pane and this screen.
    Absent,
    /// Exactly one occurrence number is open for it.
    One(u64),
    /// Several distinct numbers are open for one card on one screen. Nothing here can tell which
    /// asking the screen is showing, and picking one would type an answer into another.
    Conflict,
}

/// What the open rows for this pane, this content and this revision retained.
///
/// A bare id is not a different card from that card's first occurrence: both are number zero, and
/// they are counted as one number here.
fn retained_reference_prompt_occurrence_from_open(
    open: Vec<ferryx_agent_control::pending_input::PendingInput>,
    session_id: &str,
    content: &str,
    screen_revision: &str,
) -> RetainedOccurrence {
    let mut numbers: Vec<u64> = Vec::new();
    for input in open {
        if input.session_id != session_id || input.screen_revision != screen_revision {
            continue;
        }
        if reference_prompt_content_id(&input.prompt_id) != content {
            continue;
        }
        let number = reference_prompt_occurrence_number(&input.prompt_id);
        if !numbers.contains(&number) {
            numbers.push(number);
        }
    }
    match numbers.as_slice() {
        [] => RetainedOccurrence::Absent,
        [number] => RetainedOccurrence::One(*number),
        _ => RetainedOccurrence::Conflict,
    }
}

fn restart_scope_error(
    code: ScopeErrorCode,
    retryable: bool,
    message: impl Into<String>,
) -> ScopeError {
    ScopeError {
        code,
        message: message.into(),
        retryable,
        details: serde_json::Value::Null,
    }
}

/// [reference_prompt_occurrence], with the occurrence a previous run of the daemon journaled.
///
/// The occurrence ledger is process-local, so after a restart a re-asked question would get the
/// first asking's id and an answer to that earlier asking would be typed into the pending one.
/// The id is read back out of the same ledger the pre-write check reads, so the two cannot
/// disagree, and it is taken only from one matching open row, never from a request or an answer.
///
/// A read that cannot say which asking the screen shows is refused instead of answered: two open
/// rows for one card on one screen are [ScopeErrorCode::RequestConflict], and a journal that
/// cannot be read is [ScopeErrorCode::InventoryIncomplete]. Neither exposes an id, and neither
/// writes a row, so a third asking cannot be minted over the two that are already pending.
///
/// A caller with no durable journal (`read_open == None`) behaves exactly as
/// [reference_prompt_occurrence]: nothing durable exists to restore.
pub async fn reference_prompt_occurrence_after_restart_with_reader<F>(
    read_open: Option<F>,
    session_id: &str,
    prompt: Option<ReferencePrompt>,
    screen_revision: &str,
) -> Result<Option<ReferencePrompt>, ScopeError>
where
    F: FnOnce() -> Result<Vec<ferryx_agent_control::pending_input::PendingInput>, String>
        + Send
        + 'static,
{
    reference_prompt_occurrence_after_restart_with_reader_in(
        reference_occurrence_ledger(),
        read_open,
        session_id,
        prompt,
        screen_revision,
    )
    .await
}

/// The journal is read before the ledger is touched, so a refused lookup leaves the occurrence a
/// later write would name exactly as this process found it, and no lock is held across the read.
pub async fn reference_prompt_occurrence_after_restart_with_reader_in<F>(
    ledger: &Mutex<ReferenceOccurrenceLedger>,
    read_open: Option<F>,
    session_id: &str,
    prompt: Option<ReferencePrompt>,
    screen_revision: &str,
) -> Result<Option<ReferencePrompt>, ScopeError>
where
    F: FnOnce() -> Result<Vec<ferryx_agent_control::pending_input::PendingInput>, String>
        + Send
        + 'static,
{
    let Some(read_open) = read_open else {
        return Ok(reference_prompt_occurrence_in(
            ledger,
            session_id,
            prompt,
            screen_revision,
        ));
    };
    let Some(detected) = prompt else {
        reference_prompt_occurrence_in(ledger, session_id, None, screen_revision);
        return Ok(None);
    };
    let content = reference_prompt_content_id(&detected.id).to_string();
    let session = session_id.to_string();
    let revision = screen_revision.to_string();
    let lookup_content = content.clone();
    let retained = ferryx_foundation::blocking::run_blocking(move || {
        let open = read_open().map_err(ferryx_foundation::ipc_error::IpcError::internal)?;
        Ok(retained_reference_prompt_occurrence_from_open(
            open,
            &session,
            &lookup_content,
            &revision,
        ))
    })
    .await;
    let retained = match retained {
        Ok(RetainedOccurrence::Absent) => None,
        Ok(RetainedOccurrence::One(number)) => Some(number),
        Ok(RetainedOccurrence::Conflict) => {
            return Err(restart_scope_error(
                ScopeErrorCode::RequestConflict,
                false,
                "the pane has more than one asking of this card open on this screen, \
                 so the asking on screen cannot be told apart from the others",
            ));
        }
        Err(error) => {
            tracing::warn!(%error, session_id, "the pending-input journal was not read for a card");
            return Err(restart_scope_error(
                ScopeErrorCode::InventoryIncomplete,
                true,
                "the pane's answer journal could not be read, \
                 so the asking on screen could not be identified",
            ));
        }
    };
    let Some(prompt) =
        reference_prompt_occurrence_in(ledger, session_id, Some(detected), screen_revision)
    else {
        return Ok(None);
    };
    let Some(number) = settle_reference_prompt_occurrence(ledger, session_id, &content, retained)
    else {
        return Ok(Some(prompt));
    };
    let id = reference_prompt_public_id(&content, number);
    if prompt.id == id {
        return Ok(Some(prompt));
    }
    Ok(Some(ReferencePrompt { id, ..prompt }))
}

// ---------------------------------------------------------------------------------------------
// The serialized answer
// ---------------------------------------------------------------------------------------------

/// One answer's work, run while the target's input step is held.
pub type ReferenceAnswerFuture<'a> = BoxFuture<'a, ReferenceInputOutcome>;

/// The per-pane input step a prompt answer shares with submit and Stop.
///
/// [ReferenceInputQueue] takes that step for submit and Stop, so an answer that took a step of
/// its own would race the transaction it has to be ordered against. [ReferenceQueueStep] is the
/// real adapter over that one queue; the answer path takes this trait, so the route layer wires
/// the queue's adapter and a test can drive its own step. Never a second lock.
pub trait ReferencePaneStep: Send + Sync {
    /// Run `op` while holding this target's input step.
    fn run<'a>(
        &'a self,
        target: &'a ReferenceTargetRef,
        op: Box<dyn FnOnce() -> ReferenceAnswerFuture<'a> + Send + 'a>,
    ) -> ReferenceAnswerFuture<'a>;

    /// Asked inside the step, right before an answer writes its first key and again right before
    /// its confirming key: a human draft that appeared while the answer awaited a read refuses
    /// the key. A step with no draft tracking has nothing to refuse.
    fn check_before_write(&self, _target: &ReferenceTargetRef) -> Result<(), RefusalCode> {
        Ok(())
    }
}

/// The real [ReferencePaneStep]: the route layer's own [ReferenceInputQueue].
///
/// Submit, Stop and prompt answers then take the SAME step for a target, which is the ordering
/// the contract requires. The route layer constructs one queue and one adapter over it:
///
/// ```ignore
/// let queue = ReferenceInputQueue::new();
/// let step = ReferenceQueueStep::new(&queue);
/// // submit/Stop: queue.submit(..), queue.stop(..)
/// // answer:      answers.answer(&request, &step, &screen, &writer, &clock)
/// ```
pub struct ReferenceQueueStep<'a> {
    queue: &'a ReferenceInputQueue,
}

impl<'a> ReferenceQueueStep<'a> {
    /// The adapter over the one queue the route layer shares with submit and Stop.
    pub fn new(queue: &'a ReferenceInputQueue) -> Self {
        Self { queue }
    }
}

impl ReferencePaneStep for ReferenceQueueStep<'_> {
    fn run<'a>(
        &'a self,
        target: &'a ReferenceTargetRef,
        op: Box<dyn FnOnce() -> ReferenceAnswerFuture<'a> + Send + 'a>,
    ) -> ReferenceAnswerFuture<'a> {
        Box::pin(async move { self.queue.run_under_step(target, op()).await })
    }

    fn check_before_write(&self, target: &ReferenceTargetRef) -> Result<(), RefusalCode> {
        self.queue
            .check_human_draft_before_write(&target.target.backend_session_id)
    }
}

/// A fresh, read-only screen read for one target, taken inside the pane step.
///
/// The route implements this over the screen lane's `snapshot_reference_screen` (the
/// authenticated backend's mirror and the segmented history it already holds). This module never
/// reads a pane, never resizes one and never writes input through it.
pub trait ReferenceAnswerScreenReader: Send + Sync {
    fn read_screen<'a>(
        &'a self,
        target: &'a ReferenceTargetRef,
    ) -> BoxFuture<'a, Result<ReferenceScreenSnapshot, String>>;
}

/// One answer the route layer has authorized and wants sent to the original pane.
pub struct ReferenceAnswerRequest<'a> {
    /// The owning target: host + owner + daemon incarnation + backend session.
    pub target: &'a ReferenceTargetRef,
    /// The request id the mutation envelope carries.
    pub request_id: &'a str,
    /// The card the user answered: its id, the screen revision it was rendered from, the answer.
    pub payload: &'a ReferencePromptAnswerPayload,
    /// What the caller read about the pane's own session, for the OmO arm.
    pub session: ReferencePromptSession<'a>,
    /// The registry id of the pane the answer is sent to, as the route reads it for that pane.
    /// The card is re-detected under this agent, never under the agent stored on the card, so
    /// the OmO arm's trust rule for a `claude` or unnamed pane applies again at answer time.
    pub agent: &'a str,
    /// Whether this caller may mutate at all. Asked before the read and again before the first
    /// key, so a revoke that lands mid-flight cannot be ignored.
    pub authorize: &'a (dyn Fn() -> Result<(), ScopeError> + Send + Sync),
    /// Whether the caller is still there. A key for a caller that has gone is not pressed.
    pub alive: &'a (dyn Fn() -> bool + Send + Sync),
}

/// The single-use ledger: a card answered once is not answered again.
#[derive(Debug, Default)]
struct ReferenceAnswerLedger {
    order: VecDeque<String>,
    answered: HashSet<String>,
}

impl ReferenceAnswerLedger {
    fn is_answered(&self, key: &str) -> bool {
        self.answered.contains(key)
    }

    fn record(&mut self, key: String) {
        if self.answered.insert(key.clone()) {
            self.order.push_back(key);
        }
        while self.order.len() > REFERENCE_ANSWER_LEDGER_LIMIT {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            self.answered.remove(&oldest);
        }
    }
}

/// The answer path: fresh screen, single-use identity, serialized keys.
#[derive(Debug, Default)]
pub struct ReferencePromptAnswers {
    ledger: Mutex<ReferenceAnswerLedger>,
    /// The per-request records an answer's request id is deduped by, bounded like submit's.
    records: parking_lot::Mutex<ReferenceInputRecords>,
}

impl ReferencePromptAnswers {
    pub fn new() -> Self {
        Self::default()
    }

    /// Answer one prompt on its original pane.
    ///
    /// Everything happens inside `step`'s one target step: the fresh read, the card's
    /// re-detection, the plan and every key. Nothing is read or sent outside it, so an answer
    /// cannot interleave with a submit, a Stop or another answer for the same pane.
    pub async fn answer<'r>(
        &'r self,
        request: &'r ReferenceAnswerRequest<'r>,
        step: &'r dyn ReferencePaneStep,
        screen: &'r dyn ReferenceAnswerScreenReader,
        writer: &'r dyn ReferenceInputWriter,
        clock: &'r dyn ReferenceInputClock,
    ) -> ReferenceInputOutcome {
        // A malformed answer is malformed whatever the pane shows: it is refused before anything
        // is read, sent or recorded, so the same id may be used again with a corrected answer.
        if request.payload.answer.variant_count() != 1 {
            return refused(
                ScopeErrorCode::InvalidRequest,
                false,
                REFERENCE_PROMPT_ONE_ANSWER_MESSAGE,
            );
        }
        if request.payload.prompt_id.trim().is_empty()
            || request.payload.screen_revision.trim().is_empty()
        {
            return refused(
                ScopeErrorCode::InvalidRequest,
                false,
                REFERENCE_PROMPT_STALE_SCREEN_MESSAGE,
            );
        }
        let target = request.target;
        // The request id is deduped like submit's and Stop's: an identical retry of an answer that
        // was delivered returns its recorded receipt (the card's single-use ledger would refuse it),
        // and the same id with another answer is a conflict.
        let key = answer_record_key(target, request.request_id);
        let fingerprint = reference_answer_fingerprint(request.payload);
        let claim = self.records.lock().claim(&key, &fingerprint);
        match claim {
            Claim::Fresh => {}
            Claim::Duplicate(state) => return state.into_outcome(),
            Claim::InFlight => {
                return refused(
                    ScopeErrorCode::RequestConflict,
                    false,
                    REFERENCE_REQUEST_IN_FLIGHT_MESSAGE,
                );
            }
            Claim::Conflict => {
                return refused(
                    ScopeErrorCode::RequestConflict,
                    false,
                    REFERENCE_REQUEST_CONFLICT_MESSAGE,
                );
            }
        }
        let dispatched = AtomicBool::new(false);
        let guard = SettleOnDrop::new(&self.records, &key, &dispatched);
        let tracked = DispatchTrackingWriter {
            inner: writer,
            dispatched: &dispatched,
        };
        let outcome = self
            .answer_in_step(request, step, screen, &tracked, clock)
            .await;
        guard.settle(&outcome);
        outcome
    }

    fn answer_in_step<'a>(
        &'a self,
        request: &'a ReferenceAnswerRequest<'a>,
        step: &'a dyn ReferencePaneStep,
        screen: &'a dyn ReferenceAnswerScreenReader,
        writer: &'a dyn ReferenceInputWriter,
        clock: &'a dyn ReferenceInputClock,
    ) -> ReferenceAnswerFuture<'a> {
        let work: Box<dyn FnOnce() -> ReferenceAnswerFuture<'a> + Send + 'a> =
            Box::new(move || {
                Box::pin(async move {
                    self.answer_under_step(request, step, screen, writer, clock)
                        .await
                })
            });
        step.run(request.target, work)
    }

    async fn answer_under_step(
        &self,
        request: &ReferenceAnswerRequest<'_>,
        step: &dyn ReferencePaneStep,
        screen: &dyn ReferenceAnswerScreenReader,
        writer: &dyn ReferenceInputWriter,
        clock: &dyn ReferenceInputClock,
    ) -> ReferenceInputOutcome {
        if let Err(error) = (request.authorize)() {
            return ReferenceInputOutcome::NotTyped { error };
        }
        if !(request.alive)() {
            return refused(
                ScopeErrorCode::Unauthorized,
                false,
                REFERENCE_CALLER_GONE_MESSAGE,
            );
        }

        if reference_prompt_card(&request.payload.prompt_id).is_none() {
            return refused(
                ScopeErrorCode::InvalidRequest,
                false,
                REFERENCE_PROMPT_UNKNOWN_CARD_MESSAGE,
            );
        }

        // A custom answer is typed into the pane as it stands: a newline or any other control
        // byte inside it would act as a key (an early Enter submits part of the answer and the
        // rest lands in whatever the agent shows next), so such text is refused untyped.
        if request
            .payload
            .answer
            .custom_text
            .as_deref()
            // Checked as sent, not trimmed: a leading Enter is as much a key as one inside. Only
            // the omo family's text fields take lines, as one bracketed paste.
            .is_some_and(|text| {
                text.chars().any(|ch| {
                    ch.is_control()
                        && !(matches!(ch, '\n' | '\r') && omo_runtime_agent(request.agent))
                })
            })
        {
            return refused(
                ScopeErrorCode::InvalidRequest,
                false,
                REFERENCE_PROMPT_INVALID_ANSWER_MESSAGE,
            );
        }

        // Single use: a card already answered is refused before the pane is read again.
        let ledger_key = answer_ledger_key(request);
        let answered = self
            .ledger
            .lock()
            .map(|ledger| ledger.is_answered(&ledger_key))
            .unwrap_or(false);
        if answered {
            return refused(
                ScopeErrorCode::RequestConflict,
                false,
                REFERENCE_PROMPT_REPLAYED_ANSWER_MESSAGE,
            );
        }

        // The screen as it is now. Its revision may differ from the card's: a timer or a spinner
        // beside a waiting card moves the screen every second, so the card's own id is what is
        // checked below.
        let fresh = match screen.read_screen(request.target).await {
            Ok(snapshot) => snapshot,
            Err(message) => {
                return refused(
                    ScopeErrorCode::Timeout,
                    true,
                    format!("{REFERENCE_PROMPT_UNREADABLE_MESSAGE}: {message}"),
                );
            }
        };
        if !fresh.is_answerable() {
            return refused(
                ScopeErrorCode::RequestConflict,
                true,
                REFERENCE_PROMPT_GAP_MESSAGE,
            );
        }
        // The card is detected again on the screen as it is now: every family's registry is
        // refreshed, and the card the user answered must still be the card on the screen.
        // The pane's own agent, never the card's: a card read on another pane must pass this
        // pane's trust rule again.
        let agent = request.agent;
        let screen_revision = fresh.revision;
        let mut screen_text = fresh.text;
        let detected =
            detect_reference_prompt_card_in_session(agent, &screen_text, &request.session);
        // The card must be the asking the user answered, not only the same content: an identical
        // re-ask after an answer is a new occurrence with its own id.
        let mut card = match detected {
            Some(card)
                if reference_prompt_current_id(session_id(request), &card.prompt().id)
                    == request.payload.prompt_id =>
            {
                card
            }
            _ => {
                return refused(
                    ScopeErrorCode::RequestConflict,
                    true,
                    REFERENCE_PROMPT_STALE_SCREEN_MESSAGE,
                );
            }
        };

        // A folded OmO widget is not answerable where it stands. Its own key opens the form, and
        // the form the screen then shows — verified to be the same asking — is what is answered.
        // Once its open key went out the pane has changed, so no later refusal may claim that
        // nothing was typed.
        let mut opened = false;
        if card.is_folded_omo() {
            // Validate first: an answer the folded card already refuses must not open the form.
            if let Err(code) = plan_answer_keys(&card, card.prompt(), &request.payload.answer, None)
            {
                return refused(code, false, REFERENCE_PROMPT_INVALID_ANSWER_MESSAGE);
            }
            // A revoke or a disconnect that landed while the screen was read stops here, before
            // the open key.
            if let Err(error) = (request.authorize)() {
                return ReferenceInputOutcome::NotTyped { error };
            }
            if !(request.alive)() {
                return refused(
                    ScopeErrorCode::Unauthorized,
                    false,
                    REFERENCE_CALLER_GONE_MESSAGE,
                );
            }
            if let Err(code) = step.check_before_write(request.target) {
                return ReferenceInputOutcome::human_draft_refused(code);
            }
            let open_key =
                reference_key_bytes(REFERENCE_OMO_OPEN_FORM_KEY).expect("the open key is mapped");
            if let Err(message) = writer.write(session_id(request), open_key).await {
                return outcome_unknown(format!(
                    "the form's open key may have reached the pane and could not be confirmed: {message}"
                ));
            }
            opened = true;
            match wait_for_open_form(request, screen, clock, agent).await {
                Ok((opened, text)) => {
                    card = opened;
                    screen_text = text;
                }
                Err(outcome) => return typed_after_open(outcome),
            }
        }

        // Reauthorize before the first key: a revoke that landed while the screen was read stops
        // here, with nothing typed.
        if let Err(error) = (request.authorize)() {
            return if opened {
                outcome_unknown(error.message)
            } else {
                ReferenceInputOutcome::NotTyped { error }
            };
        }

        let prompt = card.prompt().clone();
        let mut answer = request.payload.answer.clone();
        if let Some(text) = answer.custom_text.take() {
            let text = text.trim();
            answer.custom_text = Some(if text.contains(['\n', '\r']) {
                match shape_reference_submit(text, true) {
                    Ok(shaped) => shaped,
                    Err(code) => {
                        return refused(code, false, REFERENCE_PROMPT_INVALID_ANSWER_MESSAGE)
                    }
                }
            } else {
                text.to_string()
            });
        }
        // The keys before a typed answer open its field on these cards.
        let opens_field = answer.custom_text.is_some()
            && matches!(&card, ReferencePromptCard::Omo(card) if matches!(card.responder, OmoResponder::Question | OmoResponder::Approval));
        let planned = match plan_answer_keys(&card, &prompt, &answer, Some(screen_text.as_str())) {
            Ok(Some(planned)) => planned,
            Ok(None) => {
                return if opened {
                    outcome_unknown(REFERENCE_PROMPT_EMPTY_PLAN_MESSAGE)
                } else {
                    refused(
                        ScopeErrorCode::InvalidRequest,
                        false,
                        REFERENCE_PROMPT_EMPTY_PLAN_MESSAGE,
                    )
                };
            }
            Err(code) => {
                return if opened {
                    outcome_unknown(REFERENCE_PROMPT_INVALID_ANSWER_MESSAGE)
                } else {
                    refused(code, false, REFERENCE_PROMPT_INVALID_ANSWER_MESSAGE)
                };
            }
        };
        // Moves over a highlight this reader cannot see could never be verified before the
        // confirming key, so no row is guessed: nothing is sent.
        if !planned.moves.is_empty() && planned.expected_selected_index.is_none() {
            return if opened {
                outcome_unknown(REFERENCE_PROMPT_CARET_UNSUPPORTED_MESSAGE)
            } else {
                caret_unsupported()
            };
        }
        // Every key is mapped before the first goes out: a plan this reader cannot send types
        // nothing at all, rather than its first half.
        let bytes_of = |steps: &[ReferenceKeyStep]| {
            steps
                .iter()
                .map(reference_key_step_bytes)
                .collect::<Result<Vec<_>, _>>()
        };
        let (moves, commit, follow) = match (
            bytes_of(&planned.moves),
            reference_key_step_bytes(&planned.commit),
            bytes_of(&planned.follow),
        ) {
            (Ok(moves), Ok(commit), Ok(follow)) => (moves, commit, follow),
            (Err(code), _, _) | (_, Err(code), _) | (_, _, Err(code)) => {
                return if opened {
                    outcome_unknown(REFERENCE_PROMPT_UNKNOWN_KEY_MESSAGE)
                } else {
                    refused(code, false, REFERENCE_PROMPT_UNKNOWN_KEY_MESSAGE)
                };
            }
        };
        if moves
            .iter()
            .chain(std::iter::once(&commit))
            .chain(&follow)
            .all(Vec::is_empty)
        {
            return if opened {
                outcome_unknown(REFERENCE_PROMPT_EMPTY_PLAN_MESSAGE)
            } else {
                refused(
                    ScopeErrorCode::InvalidRequest,
                    false,
                    REFERENCE_PROMPT_EMPTY_PLAN_MESSAGE,
                )
            };
        }

        let mut keys = AnswerKeys {
            request,
            writer,
            sent: 0,
            opened,
        };
        // The step checked for a human draft when it was taken; the reads since then awaited.
        if let Err(code) = step.check_before_write(request.target) {
            return keys.draft_refused(code);
        }
        for bytes in &moves {
            if let Err(outcome) = keys.write(bytes).await {
                return outcome;
            }
            clock.sleep_ms(REFERENCE_PROMPT_STEP_GAP_MS).await;
        }
        // The confirming key acts on whatever row is highlighted when it lands: it goes out only
        // once a fresh read shows the same asking with the planned row highlighted. A move the
        // pane swallowed, a card that left or was replaced, or a revoke stops here with the moves
        // reported, and the confirming key is never sent and never retried.
        if planned.verifies_before_commit() {
            if let Err(outcome) =
                verify_before_commit(request, screen, clock, &card, &planned, &keys).await
            {
                return outcome;
            }
            if let Err(code) = step.check_before_write(request.target) {
                return keys.draft_refused(code);
            }
        }
        if let Err(outcome) = keys.write(&commit).await {
            return outcome;
        }
        for (step, bytes) in planned.follow.iter().zip(&follow) {
            if bytes.is_empty() {
                continue;
            }
            clock.sleep_ms(REFERENCE_PROMPT_STEP_GAP_MS).await;
            if opens_field && step.text.is_some() {
                if let Err(outcome) = wait_for_text_field(request, screen, clock, &keys).await {
                    return outcome;
                }
            }
            if let Err(outcome) = keys.write(bytes).await {
                return outcome;
            }
        }

        // Committed: this card is not answered twice. The record is taken under the pane's step,
        // so a second answer for the same card waits here and is refused rather than racing this
        // one.
        if let Ok(mut ledger) = self.ledger.lock() {
            ledger.record(ledger_key);
        }
        mark_reference_prompt_answered(
            session_id(request),
            &request.payload.prompt_id,
            &screen_revision,
        );
        // OmO (maho) moves a form answered with typed text to its Submit tab, where it waits for
        // one more Enter; an option it submits by itself. The typed answer is only given once the
        // review it opened is submitted.
        if let (Some(text), ReferencePromptCard::Omo(answered)) =
            (&request.payload.answer.custom_text, &card)
        {
            if answered.responder == OmoResponder::Question {
                if let Err(outcome) = submit_review_of_typed_answer(
                    request,
                    step,
                    screen,
                    clock,
                    &mut keys,
                    &answered.prompt.id,
                    text,
                )
                .await
                {
                    return outcome;
                }
            }
        }
        ReferenceInputOutcome::Accepted {
            receipt: DeliveryReceipt {
                request_id: request.request_id.to_string(),
                target: request.target.target.clone(),
                stage: DeliveryStage::Accepted,
            },
        }
    }
}

/// Wait for the form OmO's folded widget opens into, and verify it is the same asking.
///
/// Upstream polls for its settle window and refuses the answer unless the form shows the call and
/// the question the widget named; a shortcut that does not open the form fails closed before any
/// answer text goes out.
async fn wait_for_open_form(
    request: &ReferenceAnswerRequest<'_>,
    screen: &dyn ReferenceAnswerScreenReader,
    clock: &dyn ReferenceInputClock,
    agent: &str,
) -> Result<(ReferencePromptCard, String), ReferenceInputOutcome> {
    let deadline = clock.now_ms().saturating_add(REFERENCE_PROMPT_SETTLE_MS);
    loop {
        if !(request.alive)() {
            return Err(refused(
                ScopeErrorCode::Unauthorized,
                false,
                REFERENCE_CALLER_GONE_MESSAGE,
            ));
        }
        if clock.now_ms() >= deadline {
            return Err(refused(
                ScopeErrorCode::RequestConflict,
                true,
                REFERENCE_PROMPT_FOLDED_FORM_MESSAGE,
            ));
        }
        if let Ok(snapshot) = screen.read_screen(request.target).await {
            if snapshot.is_answerable() {
                if let Some(card) =
                    detect_reference_prompt_card_in_session(agent, &snapshot.text, &request.session)
                {
                    if card.prompt().id == reference_prompt_content_id(&request.payload.prompt_id)
                        && !card.is_folded_omo()
                    {
                        return Ok((card, snapshot.text));
                    }
                }
            }
        }
        clock.sleep_ms(REFERENCE_PROMPT_OPEN_POLL_MS).await;
    }
}

/// After a typed answer to an OmO question: when the screen next shows that form's review with
/// every question answered and this answer among them, submit it. Anything else the screen moves
/// on to (the next question, the agent's work, no form at all) is left as it is, and so is the
/// question still showing when the settle window ends.
async fn submit_review_of_typed_answer(
    request: &ReferenceAnswerRequest<'_>,
    step: &dyn ReferencePaneStep,
    screen: &dyn ReferenceAnswerScreenReader,
    clock: &dyn ReferenceInputClock,
    keys: &mut AnswerKeys<'_, '_>,
    answered_id: &str,
    text: &str,
) -> Result<(), ReferenceInputOutcome> {
    let deadline = clock.now_ms().saturating_add(REFERENCE_PROMPT_SETTLE_MS);
    let review = loop {
        if !(request.alive)() || clock.now_ms() >= deadline {
            return Ok(());
        }
        if let Ok(snapshot) = screen.read_screen(request.target).await {
            if snapshot.is_answerable() {
                match detect_reference_prompt_card_in_session(
                    request.agent,
                    &snapshot.text,
                    &request.session,
                ) {
                    // The answered question (or its typed field) still shows: not moved yet.
                    Some(ReferencePromptCard::Omo(card))
                        if card.prompt.id == answered_id
                            || card.responder == OmoResponder::Typing => {}
                    Some(ReferencePromptCard::Omo(card))
                        if card.responder == OmoResponder::Review =>
                    {
                        break card;
                    }
                    _ => return Ok(()),
                }
            }
        }
        clock.sleep_ms(REFERENCE_PROMPT_OPEN_POLL_MS).await;
    };
    if !omo_review_submits_answer(&review.prompt, text) {
        return Ok(());
    }
    let Some(plan) = review.option_plans.first() else {
        return Ok(());
    };
    let Ok(bytes) = plan
        .iter()
        .map(reference_key_step_bytes)
        .collect::<Result<Vec<_>, _>>()
    else {
        return Ok(());
    };
    if let Err(error) = (request.authorize)() {
        return Err(keys.revoked(error));
    }
    if let Err(code) = step.check_before_write(request.target) {
        return Err(keys.draft_refused(code));
    }
    for (index, key) in bytes.iter().enumerate() {
        if index > 0 {
            clock.sleep_ms(REFERENCE_PROMPT_STEP_GAP_MS).await;
        }
        keys.write(key).await?;
    }
    Ok(())
}

/// Whether an OmO review is the one a typed answer `text` opened: its first row is Submit, every
/// question is answered (`Submit (n/n answered)`), and one answer row reads the typed text.
fn omo_review_submits_answer(review: &ReferencePrompt, text: &str) -> bool {
    let all_answered = review
        .question
        .strip_prefix("Submit (")
        .and_then(|rest| rest.strip_suffix(" answered)"))
        .and_then(|counts| counts.split_once('/'))
        .is_some_and(|(done, total)| done.trim() == total.trim() && !done.trim().is_empty());
    let first_line = text.lines().next().unwrap_or_default().trim();
    all_answered
        && review
            .options
            .first()
            .is_some_and(|option| option.label == "Submit")
        && !first_line.is_empty()
        && review.options.iter().skip(1).any(|option| {
            option
                .label
                .split_once(": ")
                .is_some_and(|(_, shown)| shown.trim().starts_with(first_line))
        })
}

/// Read the pane until the field the answer's keys opened is showing: text typed without it
/// would act on the menu instead.
async fn wait_for_text_field(
    request: &ReferenceAnswerRequest<'_>,
    screen: &dyn ReferenceAnswerScreenReader,
    clock: &dyn ReferenceInputClock,
    keys: &AnswerKeys<'_, '_>,
) -> Result<(), ReferenceInputOutcome> {
    let deadline = clock
        .now_ms()
        .saturating_add(REFERENCE_PROMPT_CARET_BUDGET_MS);
    loop {
        if screen
            .read_screen(request.target)
            .await
            .is_ok_and(|fresh| fresh.is_answerable() && omo_input_open(&fresh.text))
        {
            return Ok(());
        }
        if clock.now_ms() >= deadline {
            return Err(keys.not_committed("the field for the typed answer did not open"));
        }
        clock.sleep_ms(REFERENCE_PROMPT_CARET_POLL_MS).await;
    }
}

/// The answer's own keys as they go out, and what a refusal must report once some have.
struct AnswerKeys<'a, 'r> {
    request: &'a ReferenceAnswerRequest<'r>,
    writer: &'a dyn ReferenceInputWriter,
    /// How many of the answer's keys reached the writer.
    sent: usize,
    /// Whether the folded form's open key went out before them.
    opened: bool,
}

impl AnswerKeys<'_, '_> {
    /// Has any key of this answer, the open key included, gone out?
    fn typed(&self) -> bool {
        self.sent > 0 || self.opened
    }

    /// A refusal: "nothing typed" only while that is still true.
    fn refusal(
        &self,
        code: ScopeErrorCode,
        retryable: bool,
        message: &str,
    ) -> ReferenceInputOutcome {
        if self.typed() {
            outcome_unknown(message)
        } else {
            refused(code, retryable, message)
        }
    }

    /// The caller's authorization was withdrawn.
    fn revoked(&self, error: ScopeError) -> ReferenceInputOutcome {
        if self.typed() {
            outcome_unknown(error.message)
        } else {
            ReferenceInputOutcome::NotTyped { error }
        }
    }

    /// A human draft appeared in the pane while the answer awaited.
    fn draft_refused(&self, code: RefusalCode) -> ReferenceInputOutcome {
        if self.typed() {
            self.not_committed(code.wire_code())
        } else {
            ReferenceInputOutcome::human_draft_refused(code)
        }
    }

    /// The confirming key is withheld: say how many keys already reached the pane.
    fn not_committed(&self, reason: &str) -> ReferenceInputOutcome {
        if self.typed() {
            let opened = if self.opened {
                " after the folded form's open key"
            } else {
                ""
            };
            outcome_unknown(format!(
                "{} move key(s) reached the pane{opened} and the confirming key was not sent: {reason}",
                self.sent
            ))
        } else {
            refused(
                ScopeErrorCode::RequestConflict,
                true,
                format!("{reason}; nothing was sent"),
            )
        }
    }

    /// Write one key after asking again whether the caller is still there and may.
    async fn write(&mut self, bytes: &[u8]) -> Result<(), ReferenceInputOutcome> {
        if bytes.is_empty() {
            return Ok(());
        }
        if !(self.request.alive)() {
            return Err(self.refusal(
                ScopeErrorCode::Unauthorized,
                false,
                REFERENCE_CALLER_GONE_MESSAGE,
            ));
        }
        if let Err(error) = (self.request.authorize)() {
            return Err(self.revoked(error));
        }
        if let Err(message) = self.writer.write(session_id(self.request), bytes).await {
            return Err(outcome_unknown(format!(
                "an answer key may have reached the pane and could not be confirmed: {message}"
            )));
        }
        self.sent += 1;
        Ok(())
    }
}

/// What a read after an answer's moves shows of the card being answered.
enum FreshCard {
    /// The same asking, with the row its screen draws highlighted.
    Same(Option<usize>),
    /// No card at all: a redraw may still be under way.
    Gone,
    /// Another card, or another asking of this one.
    Replaced,
}

fn fresh_card(
    request: &ReferenceAnswerRequest<'_>,
    answered: &ReferencePromptCard,
    text: &str,
) -> FreshCard {
    let session = session_id(request);
    // pi's id carries its cursor, and pi's own chain reader refuses a cursor off the first row:
    // its card is read with the reader that accepts the answer's own moves, and matched by its
    // content and the asking the ledger still holds.
    if let ReferencePromptCard::Pi(prompt) = answered {
        let asking = reference_prompt_current_id(session, &prompt.id) == request.payload.prompt_id;
        return match parse_pi_prompt_after_moves(text) {
            Some(parsed)
                if asking
                    && pi_prompt_content_id(&parsed.prompt.id)
                        == pi_prompt_content_id(&prompt.id) =>
            {
                FreshCard::Same(Some(parsed.selected_index))
            }
            Some(_) => FreshCard::Replaced,
            None => FreshCard::Gone,
        };
    }
    // Read without remembering: a card read mid-answer must not replace the registry's card.
    match detect_card(request.agent, text, &request.session) {
        Some(card)
            if reference_prompt_current_id(session, &card.prompt().id)
                == request.payload.prompt_id =>
        {
            FreshCard::Same(card.selected_index())
        }
        Some(_) => FreshCard::Replaced,
        None => FreshCard::Gone,
    }
}

/// Read the pane until it shows the answer's own asking with the planned row highlighted.
///
/// Polled on the transaction's clock every [REFERENCE_PROMPT_CARET_POLL_MS] for up to
/// [REFERENCE_PROMPT_CARET_BUDGET_MS], with the caller asked again before every read. A different
/// card ends the wait at once; a missing card or the wrong row is read again until the budget ends.
/// A Codex model list's footer must also still name the confirming key.
async fn verify_before_commit(
    request: &ReferenceAnswerRequest<'_>,
    screen: &dyn ReferenceAnswerScreenReader,
    clock: &dyn ReferenceInputClock,
    answered: &ReferencePromptCard,
    planned: &PlannedAnswerKeys,
    keys: &AnswerKeys<'_, '_>,
) -> Result<(), ReferenceInputOutcome> {
    let deadline = clock
        .now_ms()
        .saturating_add(REFERENCE_PROMPT_CARET_BUDGET_MS);
    loop {
        if !(request.alive)() {
            return Err(keys.refusal(
                ScopeErrorCode::Unauthorized,
                false,
                REFERENCE_CALLER_GONE_MESSAGE,
            ));
        }
        if let Err(error) = (request.authorize)() {
            return Err(keys.revoked(error));
        }
        let reason = match screen.read_screen(request.target).await {
            Ok(fresh) if fresh.is_answerable() => {
                match fresh_card(request, answered, &fresh.text) {
                    FreshCard::Same(selected_index) => {
                        let on_row = planned
                            .expected_selected_index
                            .is_none_or(|row| selected_index == Some(row));
                        let footer = !planned.footer_row_key
                            || codex_row_key_on_screen(&fresh.text).as_ref()
                                == Some(&planned.commit);
                        if on_row && footer {
                            return Ok(());
                        }
                        REFERENCE_PROMPT_CARET_MISMATCH_MESSAGE.to_string()
                    }
                    FreshCard::Replaced => {
                        return Err(keys.not_committed(REFERENCE_PROMPT_REPLACED_MESSAGE))
                    }
                    FreshCard::Gone => "the prompt is no longer on the pane's screen".to_string(),
                }
            }
            Ok(_) => "the pane's screen could not be reconstructed in full".to_string(),
            Err(message) => format!("{REFERENCE_PROMPT_UNREADABLE_MESSAGE}: {message}"),
        };
        if clock.now_ms() >= deadline {
            return Err(keys.not_committed(&reason));
        }
        clock.sleep_ms(REFERENCE_PROMPT_CARET_POLL_MS).await;
    }
}

/// The fingerprint an answer's request-id dedupe compares: the card, the screen it was rendered
/// from and the answer, so a retry that changed any of them is a conflict.
fn reference_answer_fingerprint(payload: &ReferencePromptAnswerPayload) -> String {
    let answer = &payload.answer;
    let option_index = answer
        .option_index
        .map(|index| index.to_string())
        .unwrap_or_default();
    let option_indices = answer
        .option_indices
        .as_ref()
        .map(|indices| {
            indices
                .iter()
                .map(u32::to_string)
                .collect::<Vec<_>>()
                .join(",")
        })
        .unwrap_or_default();
    let shape = format!(
        "{}{}{}",
        u8::from(answer.option_index.is_some()),
        u8::from(answer.option_indices.is_some()),
        u8::from(answer.custom_text.is_some())
    );
    reference_fingerprint(&[
        b"ferryx.reference-chat.answer.v1",
        payload.prompt_id.as_bytes(),
        payload.screen_revision.as_bytes(),
        shape.as_bytes(),
        option_index.as_bytes(),
        option_indices.as_bytes(),
        answer.custom_text.as_deref().unwrap_or_default().as_bytes(),
    ])
}

/// Marks the answer's record as dispatched the moment any key is handed to the pane, so a dropped
/// answer settles as unknown after a write and frees its id before one.
struct DispatchTrackingWriter<'a> {
    inner: &'a dyn ReferenceInputWriter,
    dispatched: &'a AtomicBool,
}

impl ReferenceInputWriter for DispatchTrackingWriter<'_> {
    fn write<'a>(
        &'a self,
        session_id: &'a str,
        data: &'a [u8],
    ) -> BoxFuture<'a, Result<(), String>> {
        self.dispatched.store(true, Ordering::SeqCst);
        self.inner.write(session_id, data)
    }
}

/// The single-use key: this target's card, as this asking of it.
fn answer_ledger_key(request: &ReferenceAnswerRequest<'_>) -> String {
    format!(
        "{}\u{1f}{}\u{1f}{}",
        reference_draft_key(request.target),
        request.payload.prompt_id,
        request.payload.screen_revision
    )
}

/// The backend session an answer's keys are typed into.
fn session_id<'a>(request: &ReferenceAnswerRequest<'a>) -> &'a str {
    request.target.target.backend_session_id.as_str()
}

fn refused(
    code: ScopeErrorCode,
    retryable: bool,
    message: impl Into<String>,
) -> ReferenceInputOutcome {
    ReferenceInputOutcome::NotTyped {
        error: ScopeError {
            code,
            message: message.into(),
            retryable,
            details: serde_json::Value::Null,
        },
    }
}

/// An answer that would move a highlight the screen does not draw in text: nothing is sent.
fn caret_unsupported() -> ReferenceInputOutcome {
    ReferenceInputOutcome::NotTyped {
        error: ScopeError {
            code: ScopeErrorCode::Unsupported,
            message: REFERENCE_PROMPT_CARET_UNSUPPORTED_MESSAGE.to_string(),
            retryable: false,
            details: serde_json::json!({ "refusalCode": REFERENCE_PROMPT_CARET_UNSUPPORTED_CODE }),
        },
    }
}

fn outcome_unknown(message: impl Into<String>) -> ReferenceInputOutcome {
    ReferenceInputOutcome::OutcomeUnknown {
        code: REFERENCE_OUTCOME_UNKNOWN_CODE.to_string(),
        message: message.into(),
    }
}

/// A refusal that came after the folded form's open key reached the pane: the pane moved, so the
/// outcome is unknown rather than "nothing typed".
fn typed_after_open(outcome: ReferenceInputOutcome) -> ReferenceInputOutcome {
    match outcome {
        ReferenceInputOutcome::NotTyped { error } => outcome_unknown(error.message),
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
    use std::sync::Arc;

    use super::super::prompt_claude::parse_claude_prompt;
    use super::super::prompt_omo::omo_form_is_trusted;
    use super::super::prompt_omp::{detect_omp_prompt_card, remember_omp_prompt};
    use super::super::types::{ReferencePromptAnswer, ReferencePromptKind};

    use tokio::sync::oneshot;
    use tokio::sync::Mutex as AsyncMutex;

    use super::super::input::ReferenceSubmitRequest;
    use super::super::types::{ReferenceSubmitOrigin, ReferenceSubmitPayload};
    use ferryx_foundation::scoped_contracts::{Epoch, TargetRef};

    // -----------------------------------------------------------------------------------------
    // Fixtures, each one already proven to parse by its own family's tests
    // -----------------------------------------------------------------------------------------

    const CLAUDE_QUESTION: &str = include_str!(
        "../../../../crates/ferryx-remote-chat/src/fixtures/claude/prompt/question.screen"
    );
    const CODEX_MENU: &str =
        include_str!("../../../../crates/ferryx-remote-chat/src/fixtures/codex/menu.txt");
    const CODEX_MODEL_LIST: &str =
        include_str!("../../../../crates/ferryx-remote-chat/src/fixtures/codex/model-list.txt");
    const CODEX_MODEL_LEVELS_MORE: &str = include_str!(
        "../../../../crates/ferryx-remote-chat/src/fixtures/codex/model-levels-more-row.txt"
    );
    const OMP_QUESTION_MOVED: &str = include_str!(
        "../../../../crates/ferryx-remote-chat/src/fixtures/omp-prompt/question-single-moved.txt"
    );
    const OMP_QUESTION: &str = include_str!(
        "../../../../crates/ferryx-remote-chat/src/fixtures/omp-prompt/question-single.txt"
    );
    const PI_DIALOG: &str = include_str!(
        "../../../../crates/ferryx-remote-chat/src/fixtures/prompt-pi/dialog-select.txt"
    );
    const OMO_FORM: &str = include_str!(
        "../../../../crates/ferryx-remote-chat/src/fixtures/prompt-omo/form-tabbed.screen"
    );
    const OMO_WIDGET: &str = include_str!(
        "../../../../crates/ferryx-remote-chat/src/fixtures/prompt-omo/widget-pending.screen"
    );
    const OMO_FORM_OPENED: &str = include_str!(
        "../../../../crates/ferryx-remote-chat/src/fixtures/prompt-omo/form-widget-opened.screen"
    );
    const OMO_ASKS_TWO: &str = include_str!(
        "../../../../crates/ferryx-remote-chat/src/fixtures/prompt-omo/asks-two-questions.jsonl"
    );
    const OMO_ASKS_FOLDED: &str = include_str!(
        "../../../../crates/ferryx-remote-chat/src/fixtures/prompt-omo/asks-folded.jsonl"
    );
    const OMO_SHELL_QUOTED: &str = include_str!(
        "../../../../crates/ferryx-remote-chat/src/fixtures/prompt-omo/form-shell-quoted.screen"
    );

    /// The revision an answer names; the reader hands the same one back unless the test moves it.
    const REVISION: &str = "rev-1";

    /// The claude question as the pane draws it after an answer's one Down: the highlight on its
    /// second row, the card otherwise unchanged.
    fn claude_question_on_row_two() -> String {
        let moved = CLAUDE_QUESTION
            .replacen("\u{276f} 1. LM-O", "  1. LM-O", 1)
            .replacen("  2. YCB-V", "\u{276f} 2. YCB-V", 1);
        assert_ne!(
            moved, CLAUDE_QUESTION,
            "the fixture draws its highlight on the first row"
        );
        moved
    }

    /// A reader that hands over the claude question, then the question with the answer's Down
    /// landed, for every read after.
    fn claude_answered_on_row_two() -> ScriptedScreen {
        ScriptedScreen::many(vec![
            Ok(snapshot(CLAUDE_QUESTION)),
            Ok(snapshot(&claude_question_on_row_two())),
        ])
    }

    fn target(backend: &str) -> ReferenceTargetRef {
        ReferenceTargetRef::without_provider_session(TargetRef {
            host_id: "host-a".into(),
            owner_id: "owner-a".into(),
            epoch: Epoch(11),
            backend_session_id: backend.into(),
        })
    }

    fn snapshot(text: &str) -> ReferenceScreenSnapshot {
        ReferenceScreenSnapshot {
            revision: REVISION.to_string(),
            title: String::new(),
            text: text.to_string(),
            truncated: false,
            gap: false,
            cols: 100,
            rows: 40,
        }
    }

    fn session(jsonl: &str) -> ReferencePromptSession<'_> {
        ReferencePromptSession {
            session_jsonl: Some(jsonl),
            agent_status: None,
            permissions: &[],
        }
    }

    fn option(index: u32) -> ReferencePromptAnswer {
        ReferencePromptAnswer {
            option_index: Some(index),
            ..Default::default()
        }
    }

    fn keys_of(step: &ReferenceKeyStep) -> Vec<String> {
        step.keys.clone()
    }

    fn ghost(id: &str, question: &str) -> ReferencePrompt {
        ReferencePrompt {
            id: id.to_string(),
            agent: "claude".into(),
            kind: ReferencePromptKind::Question,
            title: String::new(),
            question: question.to_string(),
            body: None,
            options: vec![],
            multi_select: false,
            custom_option_index: None,
            queued: None,
            steps: vec![],
            fallback: None,
            answer_status: None,
        }
    }

    // -----------------------------------------------------------------------------------------
    // The doubles: a writer that records, a clock the test drives, a screen the test hands over
    // -----------------------------------------------------------------------------------------

    #[derive(Debug, Default)]
    struct RecordingWriter {
        writes: Mutex<Vec<Vec<u8>>>,
        sessions: Mutex<Vec<String>>,
        /// Fail the write at this call index (0-based), once.
        fail_at: AtomicUsize,
        calls: AtomicUsize,
    }

    impl RecordingWriter {
        fn new() -> Self {
            Self {
                fail_at: AtomicUsize::new(usize::MAX),
                ..Self::default()
            }
        }

        fn failing_at(index: usize) -> Self {
            let writer = Self::new();
            writer.fail_at.store(index, Ordering::SeqCst);
            writer
        }

        fn log(&self) -> Vec<Vec<u8>> {
            self.writes.lock().unwrap().clone()
        }

        fn text(&self) -> Vec<String> {
            self.log()
                .iter()
                .map(|bytes| String::from_utf8_lossy(bytes).to_string())
                .collect()
        }

        /// The distinct sessions these keys reached, in the order they were first written to.
        ///
        /// A plan's steps are separate writes to the one pane an answer targets (`pane.send_keys`
        /// carries key names one at a time, and the route keeps its own gap between steps), so the
        /// raw per-write record would answer "how many writes" instead of what an answer's session
        /// assertion asks: *which* pane's session the keys reached. A step that went to another
        /// session still appears here.
        fn sessions(&self) -> Vec<String> {
            let mut distinct: Vec<String> = Vec::new();
            for session in self.sessions.lock().unwrap().iter() {
                if !distinct.contains(session) {
                    distinct.push(session.clone());
                }
            }
            distinct
        }
    }

    impl ReferenceInputWriter for RecordingWriter {
        fn write<'a>(
            &'a self,
            session_id: &'a str,
            data: &'a [u8],
        ) -> BoxFuture<'a, Result<(), String>> {
            Box::pin(async move {
                let call = self.calls.fetch_add(1, Ordering::SeqCst);
                self.sessions.lock().unwrap().push(session_id.to_string());
                if call == self.fail_at.load(Ordering::SeqCst) {
                    return Err("the transport dropped".to_string());
                }
                self.writes.lock().unwrap().push(data.to_vec());
                Ok(())
            })
        }
    }

    /// The clock's own state, shared with the futures it hands out so they can be `'static`.
    #[derive(Debug, Default)]
    struct ClockState {
        now: AtomicU64,
        sleeps: Mutex<Vec<u64>>,
    }

    /// A clock with no wall time: a settle window and a step gap are observed values, and every
    /// wait advances this clock and yields the runtime rather than sleeping.
    #[derive(Debug, Default, Clone)]
    struct ManualClock {
        state: Arc<ClockState>,
    }

    impl ManualClock {
        fn now(&self) -> u64 {
            self.state.now.load(Ordering::SeqCst)
        }

        fn sleeps(&self) -> Vec<u64> {
            self.state.sleeps.lock().unwrap().clone()
        }
    }

    impl ReferenceInputClock for ManualClock {
        fn now_ms(&self) -> u64 {
            self.now()
        }

        fn sleep_ms(&self, ms: u64) -> BoxFuture<'static, ()> {
            let state = self.state.clone();
            Box::pin(async move {
                // The test owns the time: the wait is recorded, the clock moves and the runtime
                // yields once, so a poll loop terminates without a real sleep anywhere.
                state.sleeps.lock().unwrap().push(ms);
                state.now.fetch_add(ms, Ordering::SeqCst);
                tokio::task::yield_now().await;
            })
        }
    }

    /// A screen reader that hands over the screens it was given, in order, and counts the reads.
    /// The last screen it holds is repeated for every read past the list.
    struct ScriptedScreen {
        screens: Mutex<VecDeque<Result<ReferenceScreenSnapshot, String>>>,
        reads: AtomicUsize,
    }

    impl ScriptedScreen {
        fn one(text: &str) -> Self {
            Self::many(vec![Ok(snapshot(text))])
        }

        fn many(screens: Vec<Result<ReferenceScreenSnapshot, String>>) -> Self {
            Self {
                screens: Mutex::new(screens.into_iter().collect()),
                reads: AtomicUsize::new(0),
            }
        }

        fn reads(&self) -> usize {
            self.reads.load(Ordering::SeqCst)
        }
    }

    impl ReferenceAnswerScreenReader for ScriptedScreen {
        fn read_screen<'a>(
            &'a self,
            _target: &'a ReferenceTargetRef,
        ) -> BoxFuture<'a, Result<ReferenceScreenSnapshot, String>> {
            Box::pin(async move {
                self.reads.fetch_add(1, Ordering::SeqCst);
                let mut screens = self.screens.lock().unwrap();
                if screens.len() > 1 {
                    screens.pop_front().unwrap()
                } else {
                    screens
                        .front()
                        .cloned()
                        .unwrap_or_else(|| Err("no screen".to_string()))
                }
            })
        }
    }

    /// The pane step, over one queue per target: the same step submit and Stop take.
    #[derive(Default)]
    struct SharedStep {
        locks: Mutex<HashMap<String, Arc<AsyncMutex<()>>>>,
    }

    impl SharedStep {
        fn lock_for(&self, target: &ReferenceTargetRef) -> Arc<AsyncMutex<()>> {
            self.locks
                .lock()
                .unwrap()
                .entry(reference_draft_key(target))
                .or_insert_with(|| Arc::new(AsyncMutex::new(())))
                .clone()
        }
    }

    impl ReferencePaneStep for SharedStep {
        fn run<'a>(
            &'a self,
            target: &'a ReferenceTargetRef,
            op: Box<dyn FnOnce() -> ReferenceAnswerFuture<'a> + Send + 'a>,
        ) -> ReferenceAnswerFuture<'a> {
            let lock = self.lock_for(target);
            Box::pin(async move {
                let _step = lock.lock_owned().await;
                op().await
            })
        }
    }

    fn allow() -> impl Fn() -> Result<(), ScopeError> + Send + Sync {
        || Ok(())
    }

    fn alive() -> impl Fn() -> bool + Send + Sync {
        || true
    }

    fn gone() -> impl Fn() -> bool + Send + Sync {
        || false
    }

    fn refusal() -> impl Fn() -> Result<(), ScopeError> + Send + Sync {
        || {
            Err(ScopeError {
                code: ScopeErrorCode::Unauthorized,
                message: "this device's access was revoked".to_string(),
                retryable: false,
                details: serde_json::Value::Null,
            })
        }
    }

    fn payload(
        prompt_id: &str,
        revision: &str,
        answer: ReferencePromptAnswer,
    ) -> ReferencePromptAnswerPayload {
        ReferencePromptAnswerPayload {
            prompt_id: prompt_id.to_string(),
            screen_revision: revision.to_string(),
            answer,
        }
    }

    fn assert_not_typed(outcome: &ReferenceInputOutcome, code: ScopeErrorCode) {
        match outcome {
            ReferenceInputOutcome::NotTyped { error } => assert_eq!(error.code, code, "{error:?}"),
            other => panic!("expected a refusal, got {other:?}"),
        }
    }

    fn answer_once<'a>(
        answers: &'a ReferencePromptAnswers,
        request: &'a ReferenceAnswerRequest<'a>,
        step: &'a dyn ReferencePaneStep,
        screen: &'a dyn ReferenceAnswerScreenReader,
        writer: &'a dyn ReferenceInputWriter,
        clock: &'a dyn ReferenceInputClock,
    ) -> ReferenceAnswerFuture<'a> {
        Box::pin(answers.answer(request, step, screen, writer, clock))
    }

    // -----------------------------------------------------------------------------------------
    // Detection: the chain and the five families
    // -----------------------------------------------------------------------------------------

    #[test]
    fn every_family_is_reached_by_its_own_registry_id() {
        for (agent, screen) in [
            ("claude", CLAUDE_QUESTION),
            ("codex", CODEX_MENU),
            ("omp", OMP_QUESTION),
            ("pi", PI_DIALOG),
        ] {
            let prompt = detect_reference_prompt(agent, screen)
                .unwrap_or_else(|| panic!("{agent} is a family the reference names"));
            assert_eq!(prompt.agent, agent);
            assert!(
                reference_prompt_card(&prompt.id).is_some(),
                "{agent}'s card is remembered so an answer can be planned from it"
            );
            assert_eq!(
                ReferencePromptFamily::of_agent(agent),
                Some(family_of(agent))
            );
        }
        let omo = detect_reference_prompt_in_session("omo", OMO_FORM, &session(OMO_ASKS_TWO))
            .expect("the omo form is a card");
        assert_eq!(omo.agent, "omo");
        assert_eq!(
            ReferencePromptFamily::of_agent("omo"),
            Some(ReferencePromptFamily::Omo)
        );
        assert_eq!(
            ReferencePromptFamily::of_agent(""),
            Some(ReferencePromptFamily::Omo)
        );
    }

    #[test]
    fn every_family_ships_the_frozen_detector_shape() {
        // The detectors the integration reaches through the family list are the families' own
        // frozen entry points: each claims its own id and refuses another family's screen.
        for family in ReferencePromptFamily::ALL {
            let Some(fixture) = fixture_for(family) else {
                continue;
            };
            let detector = family.detector();
            assert!(
                detector(family.agent(), fixture).is_some(),
                "{}'s own detector reads its own fixture",
                family.agent()
            );
            assert!(
                detector("prime-agent", fixture).is_none(),
                "{} claims no provider the reference does not name",
                family.agent()
            );
        }
        assert!(ReferencePromptFamily::Codex.detector()("pi", PI_DIALOG).is_none());
    }

    /// A captured prompt per family; kimi has none (its tests render one from the installed
    /// source).
    fn fixture_for(family: ReferencePromptFamily) -> Option<&'static str> {
        Some(match family {
            ReferencePromptFamily::Claude => CLAUDE_QUESTION,
            ReferencePromptFamily::Codex => CODEX_MENU,
            ReferencePromptFamily::Omo => OMO_FORM,
            ReferencePromptFamily::Omp => OMP_QUESTION,
            ReferencePromptFamily::Pi => PI_DIALOG,
            ReferencePromptFamily::Opencode => SCREEN_FAMILY_CAPTURES[0].1,
            ReferencePromptFamily::Copilot => SCREEN_FAMILY_CAPTURES[1].1,
            ReferencePromptFamily::Cline => SCREEN_FAMILY_CAPTURES[2].1,
            ReferencePromptFamily::Crush => SCREEN_FAMILY_CAPTURES[3].1,
            ReferencePromptFamily::Grok => SCREEN_FAMILY_CAPTURES[4].1,
            ReferencePromptFamily::Aider => SCREEN_FAMILY_CAPTURES[5].1,
            ReferencePromptFamily::Gjc => SCREEN_FAMILY_CAPTURES[6].1,
            ReferencePromptFamily::Cursor => SCREEN_FAMILY_CAPTURES[10].1,
            ReferencePromptFamily::Antigravity => SCREEN_FAMILY_CAPTURES[11].1,
            ReferencePromptFamily::Kimi => return None,
        })
    }

    fn family_of(agent: &str) -> ReferencePromptFamily {
        match agent {
            "claude" => ReferencePromptFamily::Claude,
            "codex" => ReferencePromptFamily::Codex,
            "omp" => ReferencePromptFamily::Omp,
            "pi" => ReferencePromptFamily::Pi,
            other => panic!("{other} has no family"),
        }
    }

    #[test]
    fn a_detector_never_claims_a_provider_the_reference_does_not_name() {
        // cursor has its own family since the logged-in capture (prompt_cursor.rs); it still
        // reaches no arm of the reference's chain on the reference fixtures.
        for agent in ["cursor", "cursor-agent"] {
            for screen in [
                CLAUDE_QUESTION,
                CODEX_MENU,
                OMP_QUESTION,
                PI_DIALOG,
                OMO_FORM,
            ] {
                assert!(
                    detect_reference_prompt(agent, screen).is_none(),
                    "{agent} read a reference fixture"
                );
            }
        }
        for agent in ["prime-agent", "droid"] {
            for screen in [
                CLAUDE_QUESTION,
                CODEX_MENU,
                OMP_QUESTION,
                PI_DIALOG,
                OMO_FORM,
            ] {
                assert!(
                    detect_reference_prompt(agent, screen).is_none(),
                    "{agent} reaches no arm of the reference's chain"
                );
            }
            assert_eq!(ReferencePromptFamily::of_agent(agent), None);
        }
        // each family's own arm refuses another family's screen
        assert!(detect_reference_prompt("claude", CODEX_MENU).is_none());
        assert!(detect_reference_prompt("codex", CLAUDE_QUESTION).is_none());
        assert!(detect_reference_prompt("omp", PI_DIALOG).is_none());
        assert!(detect_reference_prompt("pi", OMP_QUESTION).is_none());
    }

    /// The live approval/question captures of every screen-read family, by the agent that drew it.
    const SCREEN_FAMILY_CAPTURES: [(&str, &str); 12] = [
        (
            "opencode",
            include_str!("../../../../crates/ferryx-remote-chat/src/fixtures/opencode/prompt/approval.screen"),
        ),
        (
            "copilot",
            include_str!("../../../../crates/ferryx-remote-chat/src/fixtures/copilot/prompt/approval.screen"),
        ),
        (
            "cline",
            include_str!("../../../../crates/ferryx-remote-chat/src/fixtures/cline/prompt/approval.screen"),
        ),
        (
            "crush",
            include_str!("../../../../crates/ferryx-remote-chat/src/fixtures/crush/prompt/approval.screen"),
        ),
        ("grok", include_str!("../../../../crates/ferryx-remote-chat/src/fixtures/grok/prompt/approval.screen")),
        (
            "aider",
            include_str!("../../../../crates/ferryx-remote-chat/src/fixtures/aider/prompt/approval-run-shell.screen"),
        ),
        (
            "gjc",
            include_str!("../../../../crates/ferryx-remote-chat/src/fixtures/gjc/prompt/approval-ask.screen"),
        ),
        ("omp", include_str!("../../../../crates/ferryx-remote-chat/src/fixtures/omp/prompt/approval.screen")),
        (
            "omp",
            include_str!("../../../../crates/ferryx-remote-chat/src/fixtures/omp/prompt/question-single.screen"),
        ),
        (
            "omp",
            include_str!("../../../../crates/ferryx-remote-chat/src/fixtures/omp/prompt/question-multi.screen"),
        ),
        (
            "cursor",
            include_str!("../../../../crates/ferryx-remote-chat/src/fixtures/cursor/prompt/approval.screen"),
        ),
        (
            "antigravity",
            include_str!("../../../../crates/ferryx-remote-chat/src/fixtures/antigravity/prompt/approval.screen"),
        ),
    ];

    #[test]
    fn every_live_capture_is_a_card_for_its_own_agent_through_the_chain() {
        for (agent, screen) in SCREEN_FAMILY_CAPTURES {
            let card = detect_reference_prompt_card_in_session(
                agent,
                screen,
                &ReferencePromptSession::default(),
            )
            .unwrap_or_else(|| panic!("{agent}'s live capture is a card"));
            assert_eq!(card.prompt().agent, agent);
            assert_eq!(card.family().agent(), agent);
            assert_eq!(ReferencePromptFamily::of_agent(agent), Some(card.family()));
            // The chain remembers the card, and the pure planner answers its first option.
            let keys = reference_answer_keys(card.prompt(), &option(0));
            if card.prompt().multi_select {
                assert!(
                    keys.is_err(),
                    "{agent}: a multiple choice is not a single pick"
                );
            } else {
                assert!(!keys.unwrap().is_empty(), "{agent}: option 0 plans keys");
            }
        }
    }

    #[test]
    fn no_agent_reads_another_agents_live_capture() {
        let agents = [
            "claude",
            "codex",
            "omo",
            "omp",
            "pi",
            "opencode",
            "copilot",
            "cline",
            "crush",
            "grok",
            "aider",
            "kimi",
            "gjc",
            "cursor",
            "antigravity",
        ];
        for (owner, screen) in SCREEN_FAMILY_CAPTURES {
            for agent in agents {
                if agent == owner {
                    continue;
                }
                assert!(
                    detect_reference_prompt(agent, screen).is_none(),
                    "{agent} read {owner}'s capture"
                );
            }
        }
        // And no new family reads the reference families' own fixtures.
        for agent in [
            "opencode",
            "copilot",
            "cline",
            "crush",
            "grok",
            "aider",
            "kimi",
            "gjc",
            "cursor",
            "antigravity",
        ] {
            for screen in [
                CLAUDE_QUESTION,
                CODEX_MENU,
                OMP_QUESTION,
                PI_DIALOG,
                OMO_FORM,
            ] {
                assert!(
                    detect_reference_prompt(agent, screen).is_none(),
                    "{agent} read a reference fixture"
                );
            }
        }
    }

    #[test]
    fn every_screen_family_is_reached_by_its_own_registry_id() {
        for family in ReferencePromptFamily::ALL {
            if family.screen_reader().is_none() {
                continue;
            }
            assert_eq!(
                ReferencePromptFamily::of_agent(family.agent()),
                Some(family)
            );
        }
    }

    #[test]
    fn an_omo_form_is_read_for_pi_and_claude_only_after_their_own_readers() {
        // herdr names an omo pane `pi` while it waits: pi's own reader finds nothing, and the
        // omo arm then reads the form.
        let card = detect_reference_prompt_card_in_session("pi", OMO_FORM, &session(OMO_ASKS_TWO))
            .expect("the omo form is the pi arm's fall-through");
        assert_eq!(card.family(), ReferencePromptFamily::Omo);
        // a pane named claude is omo's only on evidence: with the session's call on screen the
        // form is read, and with nothing to name it, it is not.
        assert!(detect_reference_prompt_card_in_session(
            "claude",
            OMO_FORM,
            &session(OMO_ASKS_TWO)
        )
        .is_some());
        assert!(
            detect_reference_prompt_card_in_session("claude", OMO_FORM, &session("")).is_none()
        );
        // a form printed in a shell is not a card for anyone
        assert!(detect_reference_prompt("omo", OMO_SHELL_QUOTED).is_none());
    }

    #[test]
    fn the_omo_arm_is_untrusted_on_a_claude_pane_that_is_not_blocked() {
        let untrusted = ReferencePromptSession {
            session_jsonl: None,
            agent_status: Some("idle"),
            permissions: &[],
        };
        let trusted = ReferencePromptSession {
            session_jsonl: None,
            agent_status: Some("blocked"),
            permissions: &[],
        };
        // with nothing on the screen to name the form, a claude pane's status is the evidence
        assert!(omo_card("claude", OMO_FORM, &untrusted).is_none());
        assert!(omo_card("claude", OMO_FORM, &trusted).is_some());
        assert!(!omo_form_is_trusted("claude", Some("idle")));
        assert!(omo_form_is_trusted("claude", Some("blocked")));
        assert!(omo_form_is_trusted("omo", None));
        // pin parity (prompt.ts:2476): an unnamed pane needs the evidence a claude pane needs,
        // so the screen's own text never trusts itself
        assert!(!omo_form_is_trusted("", None));
        // the route's own entry with the session: the call on screen is the evidence, and an
        // unnamed pane with no such call yields no card
        assert!(omo_card("", OMO_FORM, &session(OMO_ASKS_TWO)).is_some());
        assert!(omo_card("", OMO_FORM, &session("")).is_none());
    }

    #[test]
    fn a_folded_widget_is_matched_against_the_session_and_an_open_form_is_not() {
        let folded =
            detect_reference_prompt_card_in_session("omo", OMO_WIDGET, &session(OMO_ASKS_FOLDED))
                .expect("the widget is a card");
        assert!(
            folded.is_folded_omo(),
            "the widget over the input box is not answerable in place"
        );
        // the opened form is the same asking, and it is answerable
        let opened = detect_reference_prompt_card_in_session(
            "omo",
            OMO_FORM_OPENED,
            &session(OMO_ASKS_FOLDED),
        )
        .expect("the opened form is a card");
        assert!(!opened.is_folded_omo());
        assert_eq!(
            folded.prompt().id,
            opened.prompt().id,
            "the route verifies the opened form by the id the widget was answered with"
        );
        // without the session's calls there is no widget to match, and no card
        assert!(detect_reference_prompt("omo", OMO_WIDGET).is_none());
    }

    // -----------------------------------------------------------------------------------------
    // Planning: the private card, the codex row key, the key table
    // -----------------------------------------------------------------------------------------

    #[test]
    fn an_id_this_module_never_detected_is_never_answered() {
        let ghost = ghost("never-detected", "?");
        assert_eq!(
            reference_answer_keys(&ghost, &option(0)),
            Err(ScopeErrorCode::InvalidRequest)
        );
    }

    #[test]
    fn a_card_answered_through_another_prompt_value_is_refused() {
        let prompt = detect_reference_prompt("claude", CLAUDE_QUESTION).expect("a claude card");
        let other = ReferencePrompt {
            question: "another asking".into(),
            ..prompt.clone()
        };
        assert_eq!(
            reference_answer_keys(&other, &option(0)),
            Err(ScopeErrorCode::RequestConflict),
            "the same id with a different card is not the card that was detected"
        );
    }

    #[test]
    fn a_codex_model_list_leaves_its_row_key_to_the_screen_and_never_guesses_one() {
        let prompt =
            detect_reference_prompt("codex", CODEX_MODEL_LIST).expect("the list is a card");
        let card = reference_prompt_card(&prompt.id).expect("the chain remembered the card");
        let answer = option(3);
        // the pure entry point has no screen: it refuses the plan rather than inventing an Enter
        assert_eq!(
            reference_answer_keys(&prompt, &answer),
            Err(ScopeErrorCode::Unsupported)
        );
        // with the screen it was planned against, the row's own key is read off that screen
        let planned = PlannedAnswerKeys::steps(
            plan_answer_keys(&card, &prompt, &answer, Some(CODEX_MODEL_LIST)).unwrap(),
        );
        assert_eq!(
            planned.last().map(keys_of),
            Some(vec!["enter".to_string()]),
            "the footer of the screen the answer was planned against names Enter"
        );
        // and the moves before it are the moves to the row
        assert!(planned[..planned.len() - 1].iter().all(|step| step.keys
            == vec!["down".to_string()]
            || step.keys == vec!["up".to_string()]));
    }

    #[test]
    fn plan_codex_model_menu_answer_uses_the_existing_row_key_plan() {
        let steps = plan_codex_model_menu_answer(CODEX_MODEL_LIST, 3).expect("model menu");
        assert_eq!(steps.last().map(keys_of), Some(vec!["enter".to_string()]));
        assert!(steps[..steps.len() - 1].iter().all(
            |step| step.keys == vec!["down".to_string()] || step.keys == vec!["up".to_string()]
        ));
        let levels = include_str!(
            "../../../../crates/ferryx-remote-chat/src/fixtures/codex/model-levels.txt"
        );
        let level = plan_codex_model_menu_answer(levels, 1).expect("level menu");
        assert_eq!(
            level.last().map(|step| step.text.clone()),
            Some(Some("s".to_string()))
        );
        assert!(level
            .iter()
            .all(|step| step.keys != vec!["enter".to_string()]));
    }

    #[test]
    fn plan_codex_model_menu_answer_refuses_a_screen_that_is_not_the_model_menu() {
        assert_eq!(
            plan_codex_model_menu_answer("hello\n", 0),
            Err(ScopeErrorCode::RequestConflict)
        );
    }

    #[test]
    fn the_route_plans_an_omp_answer_from_the_card_in_hand_not_the_registry() {
        let moved =
            detect_omp_prompt_card("omp", OMP_QUESTION_MOVED).expect("the moved menu is a card");
        let older = detect_omp_prompt_card("omp", OMP_QUESTION).expect("the menu is a card");
        assert_eq!(
            moved.prompt.id, older.prompt.id,
            "the cursor is not part of the id"
        );
        // another pane's (or an older) read lands in the registry under the same id
        remember_omp_prompt(&older);
        let card = ReferencePromptCard::Omp(moved.clone());
        let planned = plan_answer_keys(&card, &moved.prompt, &option(0), None)
            .unwrap()
            .expect("keys");
        assert_eq!(
            PlannedAnswerKeys::steps(Some(planned.clone()))
                .iter()
                .map(keys_of)
                .collect::<Vec<_>>(),
            vec![
                vec!["up".to_string()],
                vec!["up".to_string()],
                vec!["enter".to_string()]
            ],
            "the moves count from the cursor of the card being answered"
        );
        assert_eq!(planned.moves.len(), 2);
        assert_eq!(planned.commit, ReferenceKeyStep::keys(["enter"]));
        assert_eq!(
            planned.expected_selected_index,
            Some(0),
            "two rows up from the moved cursor"
        );
    }

    #[test]
    fn every_key_the_five_families_plan_has_bytes() {
        for (agent, screen, answer) in [
            ("claude", CLAUDE_QUESTION, option(1)),
            ("codex", CODEX_MENU, option(0)),
            ("omp", OMP_QUESTION, option(0)),
            ("pi", PI_DIALOG, option(1)),
        ] {
            let prompt = detect_reference_prompt(agent, screen)
                .unwrap_or_else(|| panic!("{agent} detects its own fixture"));
            let steps = reference_answer_keys(&prompt, &answer)
                .unwrap_or_else(|code| panic!("{agent} plans its own answer: {code:?}"));
            assert!(!steps.is_empty(), "{agent}'s plan has a key");
            for step in &steps {
                for key in &step.keys {
                    assert!(
                        reference_key_bytes(key).is_some(),
                        "{agent} plans {key:?}, which this reader must be able to send"
                    );
                }
                assert!(step.is_effective(), "{agent} plans no empty step");
            }
        }
    }

    #[test]
    fn a_key_name_this_reader_does_not_carry_is_refused_rather_than_approximated() {
        assert!(reference_key_bytes("f13").is_none());
        assert!(reference_key_bytes("").is_none());
        assert_eq!(
            reference_key_step_bytes(&ReferenceKeyStep::keys(["f13"])),
            Err(ScopeErrorCode::Unsupported)
        );
        for name in [
            "up",
            "down",
            "enter",
            "esc",
            "space",
            "tab",
            "shift+tab",
            "backspace",
            "right",
        ] {
            assert!(
                reference_key_bytes(name).is_some(),
                "{name} is planned by a family"
            );
        }
        assert_eq!(
            reference_key_step_bytes(&ReferenceKeyStep::typed("feat/x")).unwrap(),
            b"feat/x".to_vec()
        );
        // the key that opens a folded form is carried as one sequence, and it is not the bare Up
        assert_eq!(
            reference_key_bytes(REFERENCE_OMO_OPEN_FORM_KEY),
            Some(b"\x1b[1;3A".as_slice())
        );
        assert_ne!(
            reference_key_bytes(REFERENCE_OMO_OPEN_FORM_KEY),
            reference_key_bytes("up")
        );
    }

    // -----------------------------------------------------------------------------------------
    // Answering: fresh screen, single use, one step per pane
    // -----------------------------------------------------------------------------------------

    /// Answer the claude question on `session` as `prompt_id`, on a screen showing that card at
    /// [REVISION], and return the outcome and the keys written.
    async fn answer_claude_occurrence(
        answers: &ReferencePromptAnswers,
        session: &str,
        prompt_id: &str,
        request_id: &str,
    ) -> (ReferenceInputOutcome, Vec<String>) {
        let target = target(session);
        let writer = RecordingWriter::new();
        let clock = ManualClock::default();
        let step = SharedStep::default();
        let reader = claude_answered_on_row_two();
        let payload = payload(prompt_id, REVISION, option(1));
        let authorize = allow();
        let alive = alive();
        let request = ReferenceAnswerRequest {
            target: &target,
            request_id,
            agent: "claude",
            payload: &payload,
            session: ReferencePromptSession::default(),
            authorize: &authorize,
            alive: &alive,
        };
        let outcome = answer_once(answers, &request, &step, &reader, &writer, &clock).await;
        (outcome, writer.text())
    }

    #[tokio::test]
    async fn an_identical_re_ask_after_an_answer_is_a_new_answerable_occurrence() {
        let session = "sess-row28-reask";
        let card = detect_reference_prompt("claude", CLAUDE_QUESTION).expect("a claude card");
        let answers = ReferencePromptAnswers::new();

        // The agent asks X; the Inbox lists it and answers it.
        let first = reference_prompt_occurrence(session, Some(card.clone()), REVISION)
            .expect("X is listed");
        assert_eq!(
            first.id, card.id,
            "the first asking keeps the plain content id"
        );
        let (outcome, keys) =
            answer_claude_occurrence(&answers, session, &first.id, "req-x-1").await;
        assert!(outcome.is_typed(), "{outcome:?}");
        assert_eq!(keys, vec!["\u{1b}[B".to_string(), "\r".to_string()]);

        // Still on screen after its answer: the same occurrence, and a second answer types nothing.
        let lingering = reference_prompt_occurrence(session, Some(card.clone()), REVISION)
            .expect("still shown");
        assert_eq!(lingering.id, first.id, "one asking keeps one id");
        let (again, keys) = answer_claude_occurrence(&answers, session, &first.id, "req-x-2").await;
        assert_not_typed(&again, ScopeErrorCode::RequestConflict);
        assert!(keys.is_empty());

        // The agent moves on, then asks the identical X again: the screen is byte-identical.
        assert!(reference_prompt_occurrence(session, None, "rev-working").is_none());
        let second = reference_prompt_occurrence(session, Some(card.clone()), REVISION)
            .expect("X is listed again");
        assert_ne!(second.id, first.id, "a new asking has its own id");
        assert_eq!(reference_prompt_content_id(&second.id), card.id);

        let (outcome, keys) =
            answer_claude_occurrence(&answers, session, &second.id, "req-x-3").await;
        assert!(outcome.is_typed(), "the re-ask is answerable: {outcome:?}");
        assert_eq!(keys, vec!["\u{1b}[B".to_string(), "\r".to_string()]);

        // The first asking's id no longer names the card on screen.
        let (stale, keys) = answer_claude_occurrence(&answers, session, &first.id, "req-x-4").await;
        assert_not_typed(&stale, ScopeErrorCode::RequestConflict);
        assert!(keys.is_empty());
    }

    #[tokio::test]
    async fn a_stale_occurrence_the_answer_ledger_never_saw_is_refused_by_the_occurrence_check() {
        let session = "sess-row28-stale";
        let card = detect_reference_prompt("claude", CLAUDE_QUESTION).expect("a claude card");
        let first = reference_prompt_occurrence(session, Some(card.clone()), REVISION)
            .expect("X is listed");
        let (outcome, _) = answer_claude_occurrence(
            &ReferencePromptAnswers::new(),
            session,
            &first.id,
            "req-s-1",
        )
        .await;
        assert!(outcome.is_typed(), "{outcome:?}");
        assert!(reference_prompt_occurrence(session, None, "rev-working").is_none());
        let second =
            reference_prompt_occurrence(session, Some(card.clone()), REVISION).expect("X again");
        assert_ne!(second.id, first.id);

        // A caller still holding the first asking's id, on an answer path whose single-use ledger
        // never recorded it: only the occurrence check stands between it and the new asking.
        let fresh = ReferencePromptAnswers::new();
        let (stale, keys) = answer_claude_occurrence(&fresh, session, &first.id, "req-s-2").await;
        assert_not_typed(&stale, ScopeErrorCode::RequestConflict);
        assert!(
            keys.is_empty(),
            "the old asking's id typed into the new asking: {keys:?}"
        );
    }

    #[test]
    fn marking_a_stale_occurrence_answered_does_not_end_the_current_one() {
        let session = "sess-row28-mark";
        let card = detect_reference_prompt("claude", CLAUDE_QUESTION).expect("a claude card");
        let first = reference_prompt_occurrence(session, Some(card.clone()), REVISION)
            .expect("X")
            .id;
        mark_reference_prompt_answered(session, &first, REVISION);
        assert!(reference_prompt_occurrence(session, None, "rev-working").is_none());
        let second = reference_prompt_occurrence(session, Some(card.clone()), REVISION)
            .expect("X again")
            .id;
        assert_eq!(reference_prompt_occurrence_number(&second), 1);

        // A late mark for the first asking must not count as an answer to the second one.
        mark_reference_prompt_answered(session, &first, REVISION);
        assert!(reference_prompt_occurrence(session, None, "rev-working-2").is_none());
        let third = reference_prompt_occurrence(session, Some(card), REVISION)
            .expect("X still unanswered")
            .id;
        assert_eq!(third, second, "the unanswered asking keeps its id");
    }

    #[test]
    fn an_observer_alias_of_an_answered_omo_form_cannot_reopen_it() {
        let session = "sess-row28-omo-alias";
        let full = detect_reference_prompt_in_session(
            "omo",
            OMO_FORM,
            &ReferencePromptSession {
                session_jsonl: Some(OMO_ASKS_TWO),
                agent_status: None,
                permissions: &[],
            },
        )
        .expect("the full reader sees the form");
        let blind =
            detect_reference_prompt("omo", OMO_FORM).expect("the observer sees the form too");
        assert_ne!(
            full.id, blind.id,
            "precondition: the two readers name the form differently"
        );

        let first =
            reference_prompt_occurrence(session, Some(full.clone()), "rev-1").expect("listed");
        mark_reference_prompt_answered(session, &first.id, "rev-1");
        // The answer's keys repaint the pane; the form is still drawn and the observer reads it
        // under its own id.
        let _ = note_reference_prompt_occurrence(
            session,
            Some(&blind.id),
            "rev-2",
            ReferencePromptReader::ScreenOnly,
        );
        // A full reader re-reads the same, already-answered form: it is the same asking.
        let again = reference_prompt_occurrence(session, Some(full), "rev-2").expect("still shown");
        assert_eq!(
            again.id, first.id,
            "an answered lingering form was reopened as {}",
            again.id
        );
    }

    #[tokio::test]
    async fn a_screen_only_reader_blind_to_a_card_cannot_reopen_it_for_a_second_answer() {
        let session = "sess-row28-blind";
        let card = detect_reference_prompt("claude", CLAUDE_QUESTION).expect("a claude card");
        let answers = ReferencePromptAnswers::new();
        // A full reader (with the session record) lists the card; the observer never saw it.
        let first = reference_prompt_occurrence(session, Some(card.clone()), REVISION).expect("X");
        let (outcome, _) = answer_claude_occurrence(&answers, session, &first.id, "req-b-1").await;
        assert!(outcome.is_typed(), "{outcome:?}");

        // The pane repaints; the observer, blind to this card, reads no prompt on the new screen.
        assert!(note_reference_prompt_occurrence(
            session,
            None,
            "rev-repaint",
            ReferencePromptReader::ScreenOnly
        )
        .is_none());

        // The full reader still sees the same, already-answered card: it is the same asking.
        let lingering = reference_prompt_occurrence(session, Some(card.clone()), REVISION)
            .expect("still shown");
        assert_eq!(
            lingering.id, first.id,
            "a blind reading must not open a new asking"
        );
        let (again, keys) =
            answer_claude_occurrence(&answers, session, &lingering.id, "req-b-2").await;
        assert_not_typed(&again, ScopeErrorCode::RequestConflict);
        assert!(
            keys.is_empty(),
            "the answered card was answered a second time: {keys:?}"
        );

        // A card the observer itself saw is one it can judge gone.
        let session = "sess-row28-seen";
        let seen = note_reference_prompt_occurrence(
            session,
            Some(&card.id),
            REVISION,
            ReferencePromptReader::ScreenOnly,
        )
        .expect("seen");
        mark_reference_prompt_answered(session, &seen, REVISION);
        assert!(note_reference_prompt_occurrence(
            session,
            None,
            "rev-gone",
            ReferencePromptReader::ScreenOnly
        )
        .is_none());
        let next = reference_prompt_occurrence(session, Some(card), REVISION).expect("asked again");
        assert_ne!(
            next.id, seen,
            "an observer that could see the card may end its asking"
        );
    }
    #[tokio::test]
    async fn a_typed_denial_waits_for_its_field_and_goes_as_one_paste() {
        const MENU: &str = include_str!(
            "../../../ferryx-remote-chat/src/fixtures/prompt-omo/maho-approval.screen"
        );
        let permissions = [ferryx_remote_chat::types::PendingPermission {
            id: "permission-1".to_string(),
            session_id: "s".to_string(),
            permission: "todo".to_string(),
            tool: "todo".to_string(),
            input: serde_json::json!({ "op": "init" }),
        }];
        let session = ReferencePromptSession {
            permissions: &permissions,
            ..Default::default()
        };
        let moved = MENU
            .replace("→ Allow once", "  Allow once")
            .replace("  Deny with feedback", "→ Deny with feedback");
        let field = "Why?\n> \n enter submit  esc/ctrl+c cancel\n\n────────────\n~/proj\n";
        for (session_id, last, typed) in
            [("field-opens", field, true), ("no-field", &*moved, false)]
        {
            let prompt =
                detect_reference_prompt_in_session("maho", MENU, &session).expect("a card");
            let target = target(session_id);
            let writer = RecordingWriter::new();
            let clock = ManualClock::default();
            let step = SharedStep::default();
            let reader = ScriptedScreen::many(vec![
                Ok(snapshot(MENU)),
                Ok(snapshot(&moved)),
                Ok(snapshot(last)),
            ]);
            let answer = ReferencePromptAnswer {
                custom_text: Some("  not that\nstop\n".to_string()),
                ..Default::default()
            };
            let payload = payload(&prompt.id, REVISION, answer);
            let request = ReferenceAnswerRequest {
                target: &target,
                request_id: session_id,
                agent: "maho",
                payload: &payload,
                session,
                authorize: &allow(),
                alive: &alive(),
            };
            let answers = ReferencePromptAnswers::new();
            answer_once(&answers, &request, &step, &reader, &writer, &clock).await;
            let pasted = "\u{1b}[200~not that\rstop\u{1b}[201~".to_string();
            assert_eq!(
                writer.text().contains(&pasted),
                typed,
                "{:?}",
                writer.text()
            );
        }
    }

    /// E2E-8: maho moves a question answered with typed text to its Submit tab and waits there.
    /// The typed answer is given only once that review is submitted, as an option answer is.
    #[tokio::test]
    async fn a_typed_answer_to_a_maho_question_submits_the_review_it_opens() {
        const ASK: &str = include_str!(
            "../../../../crates/ferryx-remote-chat/src/fixtures/prompt-omo/maho-ask.screen"
        );
        const ASK_SESSION: &str = include_str!(
            "../../../../crates/ferryx-remote-chat/src/fixtures/prompt-omo/maho-ask.jsonl"
        );
        const ROWS: &str = " → 1. sqlite\n      Embedded file-based SQL database\n   2. postgres\n      Client-server PostgreSQL database\n   Type your own answer...\n";
        const HINT: &str =
            " ↑↓ move  1-9 select  space select  enter next  tab next question  c comment  esc cancel";
        assert!(
            ASK.contains(ROWS) && ASK.contains(HINT),
            "the fixture's form"
        );
        let on_own_row = ASK.replace(
            ROWS,
            "   1. sqlite\n      Embedded file-based SQL database\n   2. postgres\n      Client-server PostgreSQL database\n → Type your own answer...\n",
        );
        let typing = ASK
            .replace(
                ROWS,
                "   1. sqlite\n      Embedded file-based SQL database\n   2. postgres\n      Client-server PostgreSQL database\n   Your answer (enter to save, ↑↓ back to options, esc to discard)\n   > \n",
            )
            .replace(
                HINT,
                " enter save and next  ↑↓ back to options  tab next question  esc discard",
            );
        let review = |answered: &str| {
            ASK.replace(" → Database    Submit\n", "   Database ✓  → Submit\n")
                .replace(
                    " Which database would you like to use?\n",
                    " Review your answers\n",
                )
                .replace(
                    ROWS,
                    " → Database: GAMMA\n\n Comment (optional; unanswered questions are reported)\n >\n",
                )
                .replace(" Submit (0/1 answered) — Enter advances\n", answered)
                .replace(HINT, " enter submit  ↑↓ move  tab next question  esc back")
        };
        let submitted = |screens: Vec<String>| async move {
            let session = session(ASK_SESSION);
            let prompt =
                detect_reference_prompt_in_session("maho", ASK, &session).expect("a question card");
            let target = target("maho-review");
            let writer = RecordingWriter::new();
            let clock = ManualClock::default();
            let step = SharedStep::default();
            let reader =
                ScriptedScreen::many(screens.iter().map(|screen| Ok(snapshot(screen))).collect());
            let payload = payload(
                &prompt.id,
                REVISION,
                ReferencePromptAnswer {
                    custom_text: Some("GAMMA".to_string()),
                    ..Default::default()
                },
            );
            let request = ReferenceAnswerRequest {
                target: &target,
                request_id: "maho-review",
                agent: "maho",
                payload: &payload,
                session,
                authorize: &allow(),
                alive: &alive(),
            };
            let answers = ReferencePromptAnswers::new();
            let outcome = answer_once(&answers, &request, &step, &reader, &writer, &clock).await;
            assert!(outcome.is_typed(), "{outcome:?}");
            let text = writer.text();
            let typed = text
                .iter()
                .position(|key| key == "GAMMA")
                .unwrap_or_else(|| panic!("the answer was typed: {text:?}"));
            text[typed + 1..].iter().filter(|key| *key == "\r").count()
        };

        let all_answered = review(" Submit (1/1 answered)\n");
        assert_eq!(
            submitted(vec![
                ASK.to_string(),
                on_own_row.clone(),
                typing.clone(),
                all_answered
            ])
            .await,
            2,
            "the Enter that saves the answer, then the one that submits the review"
        );
        // A review that still misses an answer is the owner's to finish: nothing more is pressed.
        let missing = review(" Submit (0/1 answered)\n");
        assert_eq!(
            submitted(vec![ASK.to_string(), on_own_row, typing, missing]).await,
            1
        );
    }

    #[test]
    fn only_a_complete_review_naming_the_typed_answer_is_submitted() {
        let review = |question: &str, rows: &[&str]| ReferencePrompt {
            id: "review".to_string(),
            agent: "omo".to_string(),
            kind: ReferencePromptKind::Menu,
            title: "Review your answers".to_string(),
            question: question.to_string(),
            body: None,
            options: rows
                .iter()
                .map(|label| super::super::types::ReferencePromptOption {
                    label: (*label).to_string(),
                    description: None,
                })
                .collect(),
            multi_select: false,
            custom_option_index: None,
            queued: None,
            steps: Vec::new(),
            fallback: None,
            answer_status: None,
        };
        let rows = ["Submit", "Code word: GAMMA", "Comment"];
        assert!(omo_review_submits_answer(
            &review("Submit (1/1 answered)", &rows),
            "GAMMA"
        ));
        assert!(!omo_review_submits_answer(
            &review("Submit (1/2 answered)", &rows),
            "GAMMA"
        ));
        assert!(!omo_review_submits_answer(
            &review("Submit (1/1 answered)", &rows),
            "DELTA"
        ));
        assert!(!omo_review_submits_answer(
            &review("Submit (1/1 answered)", &["Code word: GAMMA", "Submit"]),
            "GAMMA"
        ));
    }

    #[tokio::test]
    async fn an_answer_is_planned_from_the_card_and_written_to_the_original_pane() {
        let prompt = detect_reference_prompt("claude", CLAUDE_QUESTION).expect("a claude card");
        let target = target("sess-1");
        let writer = RecordingWriter::new();
        let clock = ManualClock::default();
        let step = SharedStep::default();
        let reader = claude_answered_on_row_two();
        let answers = ReferencePromptAnswers::new();
        let payload = payload(&prompt.id, REVISION, option(1));
        let request = ReferenceAnswerRequest {
            target: &target,
            request_id: "req-1",
            agent: &prompt.agent,
            payload: &payload,
            session: ReferencePromptSession::default(),
            authorize: &allow(),
            alive: &alive(),
        };
        let outcome = answer_once(&answers, &request, &step, &reader, &writer, &clock).await;
        assert!(outcome.is_typed(), "{outcome:?}");
        assert_eq!(
            outcome.receipt().map(|receipt| receipt.request_id.as_str()),
            Some("req-1")
        );
        assert_eq!(
            outcome.receipt().map(|receipt| receipt.stage),
            Some(DeliveryStage::Accepted),
            "the writer took the keys: that is accepted, never providerRead"
        );
        assert_eq!(
            writer.sessions(),
            vec!["sess-1".to_string()],
            "the keys reach the pane's own session"
        );
        assert_eq!(
            writer.text(),
            vec!["\u{1b}[B".to_string(), "\r".to_string()],
            "the plan's moves then its Enter"
        );
        assert_eq!(
            reader.reads(),
            2,
            "the card is read before the first key and again before the Enter"
        );
        assert_eq!(
            clock.sleeps(),
            vec![REFERENCE_PROMPT_STEP_GAP_MS],
            "the highlight was on the planned row at the first read after the move"
        );
    }

    /// One claude answer of row 2 on `session`, read through `reader`.
    async fn answer_claude_row_two(
        session: &str,
        reader: &ScriptedScreen,
    ) -> (ReferenceInputOutcome, RecordingWriter, ManualClock) {
        let prompt = detect_reference_prompt("claude", CLAUDE_QUESTION).expect("a claude card");
        let target = target(session);
        let writer = RecordingWriter::new();
        let clock = ManualClock::default();
        let step = SharedStep::default();
        let answers = ReferencePromptAnswers::new();
        let payload = payload(&prompt.id, REVISION, option(1));
        let authorize = allow();
        let alive = alive();
        let request = ReferenceAnswerRequest {
            target: &target,
            request_id: "req-caret",
            agent: &prompt.agent,
            payload: &payload,
            session: ReferencePromptSession::default(),
            authorize: &authorize,
            alive: &alive,
        };
        let outcome = answer_once(&answers, &request, &step, reader, &writer, &clock).await;
        (outcome, writer, clock)
    }

    #[test]
    fn the_moved_claude_fixture_is_the_same_card_on_row_two() {
        let read = parse_claude_prompt(CLAUDE_QUESTION).expect("a claude card");
        let moved = parse_claude_prompt(&claude_question_on_row_two()).expect("still the card");
        assert_eq!(
            moved.prompt.id, read.prompt.id,
            "the highlight is not part of the id"
        );
        assert_eq!(read.selected_index, 0);
        assert_eq!(moved.selected_index, 1);
    }

    #[tokio::test]
    async fn an_enter_waits_for_the_highlight_to_reach_the_planned_row() {
        // The pane redraws late: two reads still show the first row, the third shows the Down.
        let reader = ScriptedScreen::many(vec![
            Ok(snapshot(CLAUDE_QUESTION)),
            Ok(snapshot(CLAUDE_QUESTION)),
            Ok(snapshot(CLAUDE_QUESTION)),
            Ok(snapshot(&claude_question_on_row_two())),
        ]);
        let (outcome, writer, clock) = answer_claude_row_two("sess-caret-converges", &reader).await;
        assert!(outcome.is_typed(), "{outcome:?}");
        assert_eq!(
            writer.text(),
            vec!["\u{1b}[B".to_string(), "\r".to_string()]
        );
        assert_eq!(
            reader.reads(),
            4,
            "the read before the keys, then three polls"
        );
        assert_eq!(
            clock.sleeps(),
            vec![
                REFERENCE_PROMPT_STEP_GAP_MS,
                REFERENCE_PROMPT_CARET_POLL_MS,
                REFERENCE_PROMPT_CARET_POLL_MS
            ]
        );
        assert!(clock.now() - REFERENCE_PROMPT_STEP_GAP_MS <= REFERENCE_PROMPT_CARET_BUDGET_MS);
    }

    #[tokio::test]
    async fn a_swallowed_move_never_gets_its_enter() {
        // The Down never lands: every read shows the highlight where it was.
        let reader = ScriptedScreen::one(CLAUDE_QUESTION);
        let (outcome, writer, clock) = answer_claude_row_two("sess-caret-swallowed", &reader).await;
        assert!(
            outcome.is_outcome_unknown(),
            "the Down went out: {outcome:?}"
        );
        assert_eq!(
            writer.log(),
            vec![b"\x1b[B".to_vec()],
            "the move only, never its Enter"
        );
        let message = outcome.wire_message().unwrap_or_default();
        assert!(message.starts_with("1 move key(s)"), "{message}");
        assert!(
            message.contains(REFERENCE_PROMPT_CARET_MISMATCH_MESSAGE),
            "{message}"
        );
        let sleeps = clock.sleeps();
        assert_eq!(sleeps.first(), Some(&REFERENCE_PROMPT_STEP_GAP_MS));
        assert!(
            sleeps[1..]
                .iter()
                .all(|ms| *ms == REFERENCE_PROMPT_CARET_POLL_MS),
            "{sleeps:?}"
        );
        assert_eq!(
            clock.now(),
            REFERENCE_PROMPT_STEP_GAP_MS + REFERENCE_PROMPT_CARET_BUDGET_MS,
            "the wait is the budget on the clock, and it ended it"
        );
    }

    #[tokio::test]
    async fn a_card_replaced_between_the_moves_and_the_enter_gets_no_enter() {
        let replaced = CLAUDE_QUESTION.replacen("3. T-LESS", "3. HOPE", 1);
        let read = parse_claude_prompt(CLAUDE_QUESTION).expect("a claude card");
        let other = parse_claude_prompt(&replaced).expect("the replacement is a card");
        assert_ne!(
            other.prompt.id, read.prompt.id,
            "precondition: another option list"
        );
        let reader =
            ScriptedScreen::many(vec![Ok(snapshot(CLAUDE_QUESTION)), Ok(snapshot(&replaced))]);
        let (outcome, writer, clock) = answer_claude_row_two("sess-caret-replaced", &reader).await;
        assert!(
            outcome.is_outcome_unknown(),
            "the Down went out: {outcome:?}"
        );
        assert_eq!(
            writer.log(),
            vec![b"\x1b[B".to_vec()],
            "no Enter into the other card"
        );
        assert!(
            outcome
                .wire_message()
                .is_some_and(|message| message.contains(REFERENCE_PROMPT_REPLACED_MESSAGE)),
            "{outcome:?}"
        );
        assert_eq!(reader.reads(), 2, "a different card ends the wait at once");
        assert_eq!(clock.sleeps(), vec![REFERENCE_PROMPT_STEP_GAP_MS]);
    }

    #[tokio::test]
    async fn a_move_over_a_color_only_highlight_is_refused_with_nothing_sent() {
        let (agent, screen) = SCREEN_FAMILY_CAPTURES[0];
        assert_eq!(agent, "opencode");
        let prompt = detect_reference_prompt(agent, screen).expect("the opencode box is a card");
        let target = target("sess-caret-unsupported");
        let writer = RecordingWriter::new();
        let clock = ManualClock::default();
        let step = SharedStep::default();
        let reader = ScriptedScreen::one(screen);
        let answers = ReferencePromptAnswers::new();
        // `Reject` is two `right`s from a button the text does not mark.
        let payload = payload(&prompt.id, REVISION, option(2));
        let request = ReferenceAnswerRequest {
            target: &target,
            request_id: "req-caret-unsupported",
            agent,
            payload: &payload,
            session: ReferencePromptSession::default(),
            authorize: &allow(),
            alive: &alive(),
        };
        let outcome = answer_once(&answers, &request, &step, &reader, &writer, &clock).await;
        match &outcome {
            ReferenceInputOutcome::NotTyped { error } => {
                assert_eq!(error.code, ScopeErrorCode::Unsupported, "{error:?}");
                assert_eq!(
                    error.details["refusalCode"], REFERENCE_PROMPT_CARET_UNSUPPORTED_CODE,
                    "{error:?}"
                );
            }
            other => panic!("nothing went out, so nothing-typed holds: {other:?}"),
        }
        assert!(
            writer.log().is_empty(),
            "no row is guessed: {:?}",
            writer.text()
        );
        assert!(clock.sleeps().is_empty());
    }

    // -----------------------------------------------------------------------------------------
    // The dialog-clear debounce: a card nobody answered ends after five distinct missing renders
    // -----------------------------------------------------------------------------------------

    /// The card the ledger still counts as waiting on `session`.
    fn fresh_ledger() -> Mutex<ReferenceOccurrenceLedger> {
        Mutex::new(ReferenceOccurrenceLedger::default())
    }

    fn awaiting(ledger: &Mutex<ReferenceOccurrenceLedger>, session: &str) -> Option<String> {
        ledger.lock().unwrap().showing(session).map(str::to_string)
    }

    fn miss(ledger: &Mutex<ReferenceOccurrenceLedger>, session: &str, revision: &str) {
        let found = note_reference_prompt_occurrence_in(
            ledger,
            session,
            None,
            revision,
            ReferencePromptReader::Full,
        );
        assert!(found.is_none());
    }

    fn show(ledger: &Mutex<ReferenceOccurrenceLedger>, session: &str, revision: &str) -> String {
        note_reference_prompt_occurrence_in(
            ledger,
            session,
            Some("card-waiting"),
            revision,
            ReferencePromptReader::Full,
        )
        .expect("the card is listed")
    }

    #[test]
    fn four_distinct_missing_renders_keep_a_waiting_card() {
        let ledger = fresh_ledger();
        let session = "sess-debounce-four";
        let first = show(&ledger, session, "rev-shown");
        for n in 1..DIALOG_CLEAR_MISSES {
            miss(&ledger, session, &format!("rev-miss-{n}"));
        }
        assert_eq!(awaiting(&ledger, session).as_deref(), Some("card-waiting"));
        // A reading that finds the card again starts the count over.
        assert_eq!(
            show(&ledger, session, "rev-back"),
            first,
            "the same asking keeps its id"
        );
        for n in 1..DIALOG_CLEAR_MISSES {
            miss(&ledger, session, &format!("rev-miss-again-{n}"));
        }
        assert_eq!(awaiting(&ledger, session).as_deref(), Some("card-waiting"));
    }

    #[test]
    fn the_same_revision_read_again_is_one_miss() {
        let ledger = fresh_ledger();
        let session = "sess-debounce-same";
        show(&ledger, session, "rev-shown");
        for _ in 0..DIALOG_CLEAR_MISSES {
            miss(&ledger, session, "rev-unchanged");
        }
        assert_eq!(
            awaiting(&ledger, session).as_deref(),
            Some("card-waiting"),
            "five reads of one frame are one missing render"
        );
    }

    #[test]
    fn the_fifth_distinct_missing_render_clears_a_waiting_card() {
        let ledger = fresh_ledger();
        let session = "sess-debounce-five";
        let first = show(&ledger, session, "rev-shown");
        for n in 1..DIALOG_CLEAR_MISSES {
            miss(&ledger, session, &format!("rev-miss-{n}"));
            assert!(
                awaiting(&ledger, session).is_some(),
                "cleared after {n} missing render(s)"
            );
        }
        miss(&ledger, session, "rev-miss-last");
        assert_eq!(awaiting(&ledger, session), None);
        // Nobody answered it, so the same card coming back is the same asking.
        assert_eq!(show(&ledger, session, "rev-shown-again"), first);
    }

    #[test]
    fn an_answered_card_is_settled_by_its_answer_and_ends_on_the_first_missing_render() {
        let ledger = fresh_ledger();
        let session = "sess-debounce-answered";
        let first = show(&ledger, session, "rev-shown");
        mark_reference_prompt_answered_in(&ledger, session, &first, "rev-shown");
        miss(&ledger, session, "rev-shown");
        assert!(
            awaiting(&ledger, session).is_some(),
            "the answer's own screen is no evidence"
        );
        miss(&ledger, session, "rev-after-answer");
        assert_eq!(awaiting(&ledger, session), None);
        assert_ne!(
            show(&ledger, session, "rev-asked-again"),
            first,
            "a new asking"
        );
    }

    #[tokio::test]
    async fn r23_revocation_after_answer_navigation_prevents_confirmation() {
        let prompt = detect_reference_prompt("claude", CLAUDE_QUESTION).expect("a claude card");
        let target = target("sess-r23-revoked");
        let writer = RecordingWriter::new();
        let clock = ManualClock::default();
        let step = SharedStep::default();
        let reader = ScriptedScreen::one(CLAUDE_QUESTION);
        let answers = ReferencePromptAnswers::new();
        let payload = payload(&prompt.id, REVISION, option(1));
        let authorize = || {
            if writer.log().is_empty() {
                Ok(())
            } else {
                refusal()()
            }
        };
        let request = ReferenceAnswerRequest {
            target: &target,
            request_id: "req-r23-revoked",
            agent: &prompt.agent,
            payload: &payload,
            session: ReferencePromptSession::default(),
            authorize: &authorize,
            alive: &alive(),
        };

        let outcome = answer_once(&answers, &request, &step, &reader, &writer, &clock).await;

        assert!(outcome.is_outcome_unknown(), "{outcome:?}");
        assert_eq!(writer.log(), vec![b"\x1b[B".to_vec()]);
        assert_eq!(clock.sleeps(), vec![REFERENCE_PROMPT_STEP_GAP_MS]);
    }

    #[tokio::test]
    async fn a_codex_level_picked_from_the_opener_row_never_sends_enter() {
        let prompt = detect_reference_prompt("codex", CODEX_MODEL_LEVELS_MORE)
            .expect("the levels list is a card");
        let target = target("sess-1");
        let writer = RecordingWriter::new();
        let clock = ManualClock::default();
        let step = SharedStep::default();
        let reader = ScriptedScreen::one(CODEX_MODEL_LEVELS_MORE);
        let answers = ReferencePromptAnswers::new();
        let payload = payload(&prompt.id, REVISION, option(2));
        let request = ReferenceAnswerRequest {
            target: &target,
            request_id: "req-1",
            agent: &prompt.agent,
            payload: &payload,
            session: ReferencePromptSession::default(),
            authorize: &allow(),
            alive: &alive(),
        };
        let _ = answer_once(&answers, &request, &step, &reader, &writer, &clock).await;
        assert!(
            !writer.text().iter().any(|write| write.contains('\r')),
            "Enter on a level row saves it as the default: {:?}",
            writer.text()
        );
    }

    #[tokio::test]
    async fn a_custom_answer_with_a_newline_is_refused_rather_than_typed_as_keys() {
        let prompt = detect_reference_prompt("claude", CLAUDE_QUESTION).expect("a claude card");
        let target = target("sess-1");
        let writer = RecordingWriter::new();
        let clock = ManualClock::default();
        let step = SharedStep::default();
        let reader = ScriptedScreen::one(CLAUDE_QUESTION);
        let answers = ReferencePromptAnswers::new();
        let answer = ReferencePromptAnswer {
            custom_text: Some("a\nb".to_string()),
            ..Default::default()
        };
        let payload = payload(&prompt.id, REVISION, answer);
        let request = ReferenceAnswerRequest {
            target: &target,
            request_id: "req-1",
            agent: &prompt.agent,
            payload: &payload,
            session: ReferencePromptSession::default(),
            authorize: &allow(),
            alive: &alive(),
        };
        let outcome = answer_once(&answers, &request, &step, &reader, &writer, &clock).await;
        assert!(
            !writer.log().iter().any(|write| write.contains(&b'\n')),
            "a newline inside the answer reaches the pane as a key: {:?}",
            writer.text()
        );
        assert_not_typed(&outcome, ScopeErrorCode::InvalidRequest);
        assert!(writer.log().is_empty(), "a refused answer types nothing");
    }

    #[tokio::test]
    async fn a_screen_that_moved_around_the_same_card_still_takes_the_answer() {
        let prompt = detect_reference_prompt("claude", CLAUDE_QUESTION).expect("a claude card");
        let target = target("sess-1");
        let writer = RecordingWriter::new();
        let clock = ManualClock::default();
        let step = SharedStep::default();
        let mut moved = snapshot(CLAUDE_QUESTION);
        moved.revision = "rev-2".to_string();
        let reader = ScriptedScreen::many(vec![Ok(moved)]);
        let answers = ReferencePromptAnswers::new();
        let payload = payload(&prompt.id, REVISION, option(0));
        let request = ReferenceAnswerRequest {
            target: &target,
            request_id: "req-1",
            agent: &prompt.agent,
            payload: &payload,
            session: ReferencePromptSession::default(),
            authorize: &allow(),
            alive: &alive(),
        };
        let outcome = answer_once(&answers, &request, &step, &reader, &writer, &clock).await;
        assert!(
            matches!(outcome, ReferenceInputOutcome::Accepted { .. }),
            "{:?}",
            outcome.wire_message()
        );
        assert!(!writer.log().is_empty(), "the answer reached the pane");
    }

    #[tokio::test]
    async fn a_card_that_no_longer_ends_the_screen_is_refused() {
        let prompt = detect_reference_prompt("claude", CLAUDE_QUESTION).expect("a claude card");
        let target = target("sess-1");
        let writer = RecordingWriter::new();
        let clock = ManualClock::default();
        let step = SharedStep::default();
        // the same revision, but the screen now shows something else entirely
        let reader = ScriptedScreen::one("$ cargo test\nrunning 12 tests\n");
        let answers = ReferencePromptAnswers::new();
        let payload = payload(&prompt.id, REVISION, option(1));
        let request = ReferenceAnswerRequest {
            target: &target,
            request_id: "req-1",
            agent: &prompt.agent,
            payload: &payload,
            session: ReferencePromptSession::default(),
            authorize: &allow(),
            alive: &alive(),
        };
        let outcome = answer_once(&answers, &request, &step, &reader, &writer, &clock).await;
        assert_not_typed(&outcome, ScopeErrorCode::RequestConflict);
        assert_eq!(
            outcome.wire_message(),
            Some(REFERENCE_PROMPT_STALE_SCREEN_MESSAGE)
        );
        assert!(writer.log().is_empty());
    }

    #[tokio::test]
    async fn a_replayed_answer_is_refused_and_sends_nothing_the_second_time() {
        let prompt = detect_reference_prompt("claude", CLAUDE_QUESTION).expect("a claude card");
        let target = target("sess-1");
        let writer = RecordingWriter::new();
        let clock = ManualClock::default();
        let step = SharedStep::default();
        let reader = claude_answered_on_row_two();
        let answers = ReferencePromptAnswers::new();
        let payload = payload(&prompt.id, REVISION, option(1));

        let mut answered_bytes = 0;
        for (attempt, request_id) in ["req-1", "req-2"].into_iter().enumerate() {
            let request = ReferenceAnswerRequest {
                target: &target,
                request_id,
                agent: &prompt.agent,
                payload: &payload,
                session: ReferencePromptSession::default(),
                authorize: &allow(),
                alive: &alive(),
            };
            let outcome = answer_once(&answers, &request, &step, &reader, &writer, &clock).await;
            if attempt == 0 {
                assert!(outcome.is_typed(), "{outcome:?}");
                answered_bytes = writer.log().len();
                assert!(answered_bytes > 0);
            } else {
                assert_not_typed(&outcome, ScopeErrorCode::RequestConflict);
                assert_eq!(
                    outcome.wire_message(),
                    Some(REFERENCE_PROMPT_REPLAYED_ANSWER_MESSAGE)
                );
                assert_eq!(
                    writer.log().len(),
                    answered_bytes,
                    "the replay wrote no byte: the same card is answered once"
                );
            }
        }
    }

    // rs-input-screen-r14-1
    #[tokio::test]
    async fn an_identical_retry_of_a_delivered_answer_returns_its_receipt_and_types_nothing() {
        let prompt = detect_reference_prompt("claude", CLAUDE_QUESTION).expect("a claude card");
        let target = target("sess-retry");
        let writer = RecordingWriter::new();
        let clock = ManualClock::default();
        let step = SharedStep::default();
        let reader = claude_answered_on_row_two();
        let answers = ReferencePromptAnswers::new();
        let payload = payload(&prompt.id, REVISION, option(1));
        let request = ReferenceAnswerRequest {
            target: &target,
            request_id: "req-retry",
            agent: &prompt.agent,
            payload: &payload,
            session: ReferencePromptSession::default(),
            authorize: &allow(),
            alive: &alive(),
        };

        let first = answer_once(&answers, &request, &step, &reader, &writer, &clock).await;
        let ReferenceInputOutcome::Accepted {
            receipt: first_receipt,
        } = &first
        else {
            panic!("the first answer is delivered: {first:?}");
        };
        let delivered = writer.log().len();

        // The response was lost and the client retries the identical request.
        let retry = answer_once(&answers, &request, &step, &reader, &writer, &clock).await;
        match &retry {
            ReferenceInputOutcome::Accepted { receipt } => assert_eq!(receipt, first_receipt),
            other => {
                panic!("an identical retry of a delivered answer returns its receipt: {other:?}")
            }
        }
        assert_eq!(
            writer.log().len(),
            delivered,
            "the retry typed nothing again"
        );
    }

    // rs-input-screen-r14-1
    #[tokio::test]
    async fn a_reused_answer_request_id_with_another_payload_is_a_conflict() {
        let prompt = detect_reference_prompt("claude", CLAUDE_QUESTION).expect("a claude card");
        let target = target("sess-reuse");
        let writer = RecordingWriter::new();
        let clock = ManualClock::default();
        let step = SharedStep::default();
        let reader = claude_answered_on_row_two();
        let answers = ReferencePromptAnswers::new();
        let first_payload = payload(&prompt.id, REVISION, option(1));
        let other_payload = payload(&prompt.id, REVISION, option(2));
        let authorize = allow();
        let alive = alive();
        let request = |payload| ReferenceAnswerRequest {
            target: &target,
            request_id: "req-reuse",
            agent: &prompt.agent,
            payload,
            session: ReferencePromptSession::default(),
            authorize: &authorize,
            alive: &alive,
        };

        let first_request = request(&first_payload);
        let first = answer_once(&answers, &first_request, &step, &reader, &writer, &clock).await;
        assert!(first.is_typed(), "{first:?}");
        let delivered = writer.log().len();

        let other_request = request(&other_payload);
        let other = answer_once(&answers, &other_request, &step, &reader, &writer, &clock).await;
        assert_not_typed(&other, ScopeErrorCode::RequestConflict);
        assert_eq!(
            other.wire_message(),
            Some(REFERENCE_REQUEST_CONFLICT_MESSAGE)
        );
        assert_eq!(
            writer.log().len(),
            delivered,
            "the conflicting reuse typed nothing"
        );
    }

    #[tokio::test]
    async fn the_answer_takes_the_panes_own_step_and_cannot_split_a_submit() {
        // One step per target, shared with the submit transaction: the answer cannot land
        // between a message's paste and its Enter.
        let prompt = detect_reference_prompt("claude", CLAUDE_QUESTION).expect("a claude card");
        let target = target("sess-1");
        let writer = Arc::new(RecordingWriter::new());
        let clock = ManualClock::default();
        let step = SharedStep::default();
        let reader = claude_answered_on_row_two();
        let answers = ReferencePromptAnswers::new();
        let payload = payload(&prompt.id, REVISION, option(1));

        let submit_writer = writer.clone();
        let receipt_target = target.target.clone();
        let (pasted, pasted_rx) = oneshot::channel::<()>();
        let submit = step.run(
            &target,
            Box::new(move || {
                Box::pin(async move {
                    assert!(submit_writer.write("sess-1", b"paste").await.is_ok());
                    let _ = pasted.send(());
                    // the pane's own turn still holds the step across this yield
                    tokio::task::yield_now().await;
                    assert!(submit_writer.write("sess-1", b"\r").await.is_ok());
                    ReferenceInputOutcome::Accepted {
                        receipt: DeliveryReceipt {
                            request_id: "submit-1".to_string(),
                            target: receipt_target,
                            stage: DeliveryStage::Accepted,
                        },
                    }
                })
            }),
        );
        let request = ReferenceAnswerRequest {
            target: &target,
            request_id: "req-1",
            agent: &prompt.agent,
            payload: &payload,
            session: ReferencePromptSession::default(),
            authorize: &allow(),
            alive: &alive(),
        };
        let answer = answer_once(&answers, &request, &step, &reader, writer.as_ref(), &clock);
        let (submitted, answered) = tokio::join!(submit, answer);
        assert!(pasted_rx.await.is_ok(), "the submit reached its paste");
        assert!(submitted.is_typed(), "{submitted:?}");
        assert!(answered.is_typed(), "{answered:?}");
        let log = writer.text();
        assert!(
            log.len() >= 3,
            "the submit's two writes and the answer's keys: {log:?}"
        );
        assert_eq!(log[0], "paste");
        assert_eq!(
            log[1], "\r",
            "the answer's keys never land between the paste and its Enter"
        );
    }

    #[tokio::test]
    async fn a_folded_form_is_opened_with_its_own_key_and_the_answer_waits_for_it() {
        let prompt =
            detect_reference_prompt_in_session("omo", OMO_WIDGET, &session(OMO_ASKS_FOLDED))
                .expect("the folded widget is a card");
        let target = target("sess-1");
        let writer = RecordingWriter::new();
        let clock = ManualClock::default();
        let step = SharedStep::default();
        let reader = ScriptedScreen::many(vec![
            Ok(snapshot(OMO_WIDGET)),
            Ok(snapshot(OMO_FORM_OPENED)),
        ]);
        let answers = ReferencePromptAnswers::new();
        let payload = payload(&prompt.id, REVISION, option(0));
        let request = ReferenceAnswerRequest {
            target: &target,
            request_id: "req-1",
            agent: &prompt.agent,
            payload: &payload,
            session: session(OMO_ASKS_FOLDED),
            authorize: &allow(),
            alive: &alive(),
        };
        let outcome = answer_once(&answers, &request, &step, &reader, &writer, &clock).await;
        let log = writer.text();
        assert_eq!(
            log.first().map(String::as_str),
            Some("\u{1b}[1;3A"),
            "the folded form is opened with the route's own key: {log:?}"
        );
        assert!(
            reader.reads() >= 2,
            "the opened form is read again before any answer key: {} read(s)",
            reader.reads()
        );
        match &outcome {
            ReferenceInputOutcome::Accepted { .. } => {
                assert!(
                    log.len() > 1,
                    "the answer's keys follow the open key: {log:?}"
                );
            }
            // the opened form's own plan decides whether keys follow; a refusal is reported,
            // never silent, and the two claims above hold either way
            other => assert!(other.wire_code().is_some(), "{other:?}"),
        }
    }

    #[tokio::test]
    async fn a_folded_form_that_never_opens_refuses_the_answer_and_says_which_key_went() {
        let prompt =
            detect_reference_prompt_in_session("omo", OMO_WIDGET, &session(OMO_ASKS_FOLDED))
                .expect("the folded widget is a card");
        let target = target("sess-1");
        let writer = RecordingWriter::new();
        let clock = ManualClock::default();
        let step = SharedStep::default();
        // the widget stays on screen: the form never opens
        let reader = ScriptedScreen::one(OMO_WIDGET);
        let answers = ReferencePromptAnswers::new();
        let payload = payload(&prompt.id, REVISION, option(0));
        let request = ReferenceAnswerRequest {
            target: &target,
            request_id: "req-1",
            agent: &prompt.agent,
            payload: &payload,
            session: session(OMO_ASKS_FOLDED),
            authorize: &allow(),
            alive: &alive(),
        };
        let outcome = answer_once(&answers, &request, &step, &reader, &writer, &clock).await;
        // rs-input-screen-r6-1: the open key already reached the pane, so the outcome is unknown,
        // never "nothing typed".
        assert!(
            outcome.is_outcome_unknown(),
            "the open key went out: {outcome:?}"
        );
        assert_eq!(
            outcome.wire_message(),
            Some(REFERENCE_PROMPT_FOLDED_FORM_MESSAGE)
        );
        assert_eq!(
            writer.text(),
            vec!["\u{1b}[1;3A".to_string()],
            "only the open key went out, and the refusal says so"
        );
        assert!(
            reader.reads() > 1,
            "the form is polled for its settle window"
        );
        assert!(
            !clock.sleeps().is_empty(),
            "the wait is the clock's, never a real sleep"
        );
        assert_eq!(
            clock.now(),
            REFERENCE_PROMPT_SETTLE_MS,
            "the settle window is measured on the clock, and it ended it"
        );
    }

    /// Authorize passes for the first `passes` calls, then the device is revoked.
    fn allow_first(passes: usize) -> impl Fn() -> Result<(), ScopeError> + Send + Sync {
        let calls = AtomicUsize::new(0);
        move || {
            if calls.fetch_add(1, Ordering::SeqCst) < passes {
                Ok(())
            } else {
                refusal()()
            }
        }
    }

    /// The caller is present for the first `passes` checks, then leaves.
    fn alive_first(passes: usize) -> impl Fn() -> bool + Send + Sync {
        let calls = AtomicUsize::new(0);
        move || calls.fetch_add(1, Ordering::SeqCst) < passes
    }

    #[tokio::test]
    async fn a_folded_open_key_is_not_sent_for_a_caller_revoked_or_gone_during_the_read() {
        // rs-prompts-r6-1: authorize and alive are checked again after the screen read and
        // before the open key, so a revoke or disconnect during the read sends nothing.
        let prompt =
            detect_reference_prompt_in_session("omo", OMO_WIDGET, &session(OMO_ASKS_FOLDED))
                .expect("the folded widget is a card");
        let target = target("sess-1");
        let clock = ManualClock::default();
        let step = SharedStep::default();
        let answers = ReferencePromptAnswers::new();
        let payload = payload(&prompt.id, REVISION, option(0));

        let writer = RecordingWriter::new();
        let reader = ScriptedScreen::many(vec![
            Ok(snapshot(OMO_WIDGET)),
            Ok(snapshot(OMO_FORM_OPENED)),
        ]);
        let revoked = allow_first(1);
        let request = ReferenceAnswerRequest {
            target: &target,
            request_id: "req-1",
            agent: &prompt.agent,
            payload: &payload,
            session: session(OMO_ASKS_FOLDED),
            authorize: &revoked,
            alive: &alive(),
        };
        let outcome = answer_once(&answers, &request, &step, &reader, &writer, &clock).await;
        assert!(
            writer.log().is_empty(),
            "a caller revoked during the read gets no open key: {:?}",
            writer.text()
        );
        assert_not_typed(&outcome, ScopeErrorCode::Unauthorized);

        let writer = RecordingWriter::new();
        let reader = ScriptedScreen::many(vec![
            Ok(snapshot(OMO_WIDGET)),
            Ok(snapshot(OMO_FORM_OPENED)),
        ]);
        let leaving = alive_first(1);
        let request = ReferenceAnswerRequest {
            target: &target,
            request_id: "req-2",
            agent: &prompt.agent,
            payload: &payload,
            session: session(OMO_ASKS_FOLDED),
            authorize: &allow(),
            alive: &leaving,
        };
        let outcome = answer_once(&answers, &request, &step, &reader, &writer, &clock).await;
        assert!(
            writer.log().is_empty(),
            "a caller gone during the read gets no open key: {:?}",
            writer.text()
        );
        assert_not_typed(&outcome, ScopeErrorCode::Unauthorized);
        assert_eq!(outcome.wire_message(), Some(REFERENCE_CALLER_GONE_MESSAGE));
    }

    #[tokio::test]
    async fn a_folded_answer_refused_after_the_open_key_reports_an_unknown_outcome() {
        // rs-input-screen-r6-1: once alt+up reached the pane, a later refusal (here a revoke
        // after the form opened) must not claim nothing was typed.
        let prompt =
            detect_reference_prompt_in_session("omo", OMO_WIDGET, &session(OMO_ASKS_FOLDED))
                .expect("the folded widget is a card");
        let target = target("sess-1");
        let writer = RecordingWriter::new();
        let clock = ManualClock::default();
        let step = SharedStep::default();
        let reader = ScriptedScreen::many(vec![
            Ok(snapshot(OMO_WIDGET)),
            Ok(snapshot(OMO_FORM_OPENED)),
        ]);
        let answers = ReferencePromptAnswers::new();
        let payload = payload(&prompt.id, REVISION, option(0));
        // the entry check and the pre-open check pass; the revoke lands while the form opens
        let revoked = allow_first(2);
        let request = ReferenceAnswerRequest {
            target: &target,
            request_id: "req-1",
            agent: &prompt.agent,
            payload: &payload,
            session: session(OMO_ASKS_FOLDED),
            authorize: &revoked,
            alive: &alive(),
        };
        let outcome = answer_once(&answers, &request, &step, &reader, &writer, &clock).await;
        assert_eq!(
            writer.text(),
            vec!["\u{1b}[1;3A".to_string()],
            "only the open key went out"
        );
        assert!(
            outcome.is_outcome_unknown(),
            "the open key reached the pane, so nothing-typed is false: {outcome:?}"
        );
    }

    #[tokio::test]
    async fn a_folded_answer_that_does_not_fit_sends_no_open_key() {
        // rs-prompts-r3-1: an answer the folded card already refuses must not open the form.
        let prompt =
            detect_reference_prompt_in_session("omo", OMO_WIDGET, &session(OMO_ASKS_FOLDED))
                .expect("the folded widget is a card");
        let target = target("sess-1");
        let writer = RecordingWriter::new();
        let clock = ManualClock::default();
        let step = SharedStep::default();
        let reader = ScriptedScreen::many(vec![
            Ok(snapshot(OMO_WIDGET)),
            Ok(snapshot(OMO_FORM_OPENED)),
        ]);
        let answers = ReferencePromptAnswers::new();
        let payload = payload(&prompt.id, REVISION, option(7));
        let request = ReferenceAnswerRequest {
            target: &target,
            request_id: "req-1",
            payload: &payload,
            agent: "omo",
            session: session(OMO_ASKS_FOLDED),
            authorize: &allow(),
            alive: &alive(),
        };
        let outcome = answer_once(&answers, &request, &step, &reader, &writer, &clock).await;
        assert!(
            writer.log().is_empty(),
            "an answer the folded card refuses sends no key, not even the open key: {:?}",
            writer.text()
        );
        assert_not_typed(&outcome, ScopeErrorCode::InvalidRequest);
        assert_eq!(
            outcome.wire_message(),
            Some(REFERENCE_PROMPT_INVALID_ANSWER_MESSAGE)
        );
    }

    #[tokio::test]
    async fn an_omo_card_is_not_answered_on_an_untrusted_claude_pane() {
        // rs-prompts-r3-2: a card detected on an omo pane is re-detected under the target pane's
        // own agent, so a claude pane that is not blocked and has no matching call is refused.
        let prompt = detect_reference_prompt("omo", OMO_FORM).expect("the omo form is a card");
        assert!(
            detect_reference_prompt("claude", OMO_FORM).is_none(),
            "the claude pane does not trust the same form on its own"
        );
        let target = target("sess-b");
        let writer = RecordingWriter::new();
        let clock = ManualClock::default();
        let step = SharedStep::default();
        let reader = ScriptedScreen::one(OMO_FORM);
        let answers = ReferencePromptAnswers::new();
        let payload = payload(&prompt.id, REVISION, option(0));
        let request = ReferenceAnswerRequest {
            target: &target,
            request_id: "req-1",
            payload: &payload,
            agent: "claude",
            session: ReferencePromptSession::default(),
            authorize: &allow(),
            alive: &alive(),
        };
        let outcome = answer_once(&answers, &request, &step, &reader, &writer, &clock).await;
        assert!(
            writer.log().is_empty(),
            "an untrusted claude pane receives no answer key: {:?}",
            writer.text()
        );
        assert_not_typed(&outcome, ScopeErrorCode::RequestConflict);
    }

    #[tokio::test]
    async fn a_gapped_screen_can_never_validate_a_revision() {
        let prompt = detect_reference_prompt("claude", CLAUDE_QUESTION).expect("a claude card");
        let target = target("sess-1");
        let writer = RecordingWriter::new();
        let clock = ManualClock::default();
        let step = SharedStep::default();
        let mut gapped = snapshot(CLAUDE_QUESTION);
        gapped.gap = true;
        let reader = ScriptedScreen::many(vec![Ok(gapped)]);
        let answers = ReferencePromptAnswers::new();
        let payload = payload(&prompt.id, REVISION, option(1));
        let request = ReferenceAnswerRequest {
            target: &target,
            request_id: "req-1",
            agent: &prompt.agent,
            payload: &payload,
            session: ReferencePromptSession::default(),
            authorize: &allow(),
            alive: &alive(),
        };
        let outcome = answer_once(&answers, &request, &step, &reader, &writer, &clock).await;
        assert_not_typed(&outcome, ScopeErrorCode::RequestConflict);
        assert_eq!(outcome.wire_message(), Some(REFERENCE_PROMPT_GAP_MESSAGE));
        assert!(writer.log().is_empty());
    }

    #[tokio::test]
    async fn a_screen_that_cannot_be_read_at_all_is_refused() {
        let prompt = detect_reference_prompt("claude", CLAUDE_QUESTION).expect("a claude card");
        let target = target("sess-1");
        let writer = RecordingWriter::new();
        let clock = ManualClock::default();
        let step = SharedStep::default();
        let reader = ScriptedScreen::many(vec![Err("the mirror is gone".to_string())]);
        let answers = ReferencePromptAnswers::new();
        let payload = payload(&prompt.id, REVISION, option(1));
        let request = ReferenceAnswerRequest {
            target: &target,
            request_id: "req-1",
            agent: &prompt.agent,
            payload: &payload,
            session: ReferencePromptSession::default(),
            authorize: &allow(),
            alive: &alive(),
        };
        let outcome = answer_once(&answers, &request, &step, &reader, &writer, &clock).await;
        assert_not_typed(&outcome, ScopeErrorCode::Timeout);
        assert!(writer.log().is_empty());
    }

    #[tokio::test]
    async fn a_revoked_caller_or_one_that_left_types_nothing() {
        let prompt = detect_reference_prompt("claude", CLAUDE_QUESTION).expect("a claude card");
        let target = target("sess-1");
        let clock = ManualClock::default();
        let step = SharedStep::default();
        let reader = ScriptedScreen::one(CLAUDE_QUESTION);
        let answers = ReferencePromptAnswers::new();
        let payload = payload(&prompt.id, REVISION, option(1));

        let writer = RecordingWriter::new();
        let request = ReferenceAnswerRequest {
            target: &target,
            request_id: "req-1",
            agent: &prompt.agent,
            payload: &payload,
            session: ReferencePromptSession::default(),
            authorize: &refusal(),
            alive: &alive(),
        };
        let outcome = answer_once(&answers, &request, &step, &reader, &writer, &clock).await;
        assert_not_typed(&outcome, ScopeErrorCode::Unauthorized);
        assert_eq!(reader.reads(), 0, "a refused caller reads nothing");
        assert!(writer.log().is_empty());

        let writer = RecordingWriter::new();
        let request = ReferenceAnswerRequest {
            target: &target,
            request_id: "req-2",
            agent: &prompt.agent,
            payload: &payload,
            session: ReferencePromptSession::default(),
            authorize: &allow(),
            alive: &gone(),
        };
        let outcome = answer_once(&answers, &request, &step, &reader, &writer, &clock).await;
        assert_not_typed(&outcome, ScopeErrorCode::Unauthorized);
        assert_eq!(outcome.wire_message(), Some(REFERENCE_CALLER_GONE_MESSAGE));
        assert!(writer.log().is_empty());
    }

    #[tokio::test]
    async fn an_answer_that_is_not_exactly_one_shape_is_refused_before_the_pane_is_read() {
        let prompt = detect_reference_prompt("claude", CLAUDE_QUESTION).expect("a claude card");
        let target = target("sess-1");
        let writer = RecordingWriter::new();
        let clock = ManualClock::default();
        let step = SharedStep::default();
        let reader = ScriptedScreen::one(CLAUDE_QUESTION);
        let answers = ReferencePromptAnswers::new();
        let ambiguous = ReferencePromptAnswer {
            option_index: Some(0),
            option_indices: Some(vec![0]),
            custom_text: None,
        };
        let payload = payload(&prompt.id, REVISION, ambiguous);
        let request = ReferenceAnswerRequest {
            target: &target,
            request_id: "req-1",
            agent: &prompt.agent,
            payload: &payload,
            session: ReferencePromptSession::default(),
            authorize: &allow(),
            alive: &alive(),
        };
        let outcome = answer_once(&answers, &request, &step, &reader, &writer, &clock).await;
        assert_not_typed(&outcome, ScopeErrorCode::InvalidRequest);
        assert_eq!(
            outcome.wire_message(),
            Some(REFERENCE_PROMPT_ONE_ANSWER_MESSAGE)
        );
        assert_eq!(reader.reads(), 0, "a malformed answer reads nothing");
        assert!(writer.log().is_empty());
    }

    #[tokio::test]
    async fn a_write_that_cannot_be_confirmed_is_unknown_and_never_replayed() {
        let prompt = detect_reference_prompt("claude", CLAUDE_QUESTION).expect("a claude card");
        let target = target("sess-1");
        // the first key is dispatched and its confirmation is lost
        let writer = RecordingWriter::failing_at(0);
        let clock = ManualClock::default();
        let step = SharedStep::default();
        let reader = ScriptedScreen::one(CLAUDE_QUESTION);
        let answers = ReferencePromptAnswers::new();
        let payload = payload(&prompt.id, REVISION, option(1));
        let request = ReferenceAnswerRequest {
            target: &target,
            request_id: "req-1",
            agent: &prompt.agent,
            payload: &payload,
            session: ReferencePromptSession::default(),
            authorize: &allow(),
            alive: &alive(),
        };
        let outcome = answer_once(&answers, &request, &step, &reader, &writer, &clock).await;
        assert!(outcome.is_outcome_unknown(), "{outcome:?}");
        assert_eq!(
            outcome.wire_code().as_deref(),
            Some(REFERENCE_OUTCOME_UNKNOWN_CODE)
        );
        assert!(
            writer.log().is_empty(),
            "the unconfirmed write recorded no byte"
        );
        // and the card is not recorded as answered, so the route's own pending record is what
        // holds it: this module never replays it by itself
        assert!(reference_answer_keys(&prompt, &option(1)).is_ok());
    }

    #[test]
    fn the_fresh_detection_refreshes_every_family_registry_the_answer_needs() {
        // The OMP planner reads the OMP lane's registry, which its own card detector does not
        // populate: the chain does.
        let prompt = detect_reference_prompt("omp", OMP_QUESTION).expect("an omp card");
        assert!(
            super::super::prompt_omp::omp_prompt_card(&prompt.id).is_some(),
            "the chain remembered the omp card its planner answers with"
        );
        // and the omo card an answer is planned from is the freshly detected one
        let omo = detect_reference_prompt_in_session("omo", OMO_FORM, &session(OMO_ASKS_TWO))
            .expect("an omo card");
        let card = reference_prompt_card(&omo.id).expect("the omo card is remembered");
        assert_eq!(card.family(), ReferencePromptFamily::Omo);
        assert_eq!(card.prompt().id, omo.id);
    }

    #[test]
    fn remembering_a_card_again_refreshes_it_in_place_and_keeps_it_answerable() {
        let prompt = detect_reference_prompt("claude", CLAUDE_QUESTION).expect("a claude card");
        let card = reference_prompt_card(&prompt.id).expect("the card is remembered");
        // a fresh read of the same card refreshes the state an answer is planned from
        remember_reference_prompt_card(&card);
        remember_reference_prompt_card(&card);
        let held = reference_prompt_card(&prompt.id).expect("still held");
        assert_eq!(held, card);
        assert!(reference_answer_keys(&prompt, &option(1)).is_ok());
        const {
            assert!(
                REFERENCE_PROMPT_CARD_LIMIT >= 16,
                "the registry holds more than a screenful"
            )
        };
    }

    #[tokio::test]
    async fn a_second_answer_for_the_same_pane_waits_its_turn_behind_the_first() {
        let prompt = detect_reference_prompt("claude", CLAUDE_QUESTION).expect("a claude card");
        let target = target("sess-1");
        let writer = Arc::new(RecordingWriter::new());
        let clock = ManualClock::default();
        let step = SharedStep::default();
        let reader = claude_answered_on_row_two();
        let answers = ReferencePromptAnswers::new();
        let payload = payload(&prompt.id, REVISION, option(1));
        let request = ReferenceAnswerRequest {
            target: &target,
            request_id: "req-1",
            agent: &prompt.agent,
            payload: &payload,
            session: ReferencePromptSession::default(),
            authorize: &allow(),
            alive: &alive(),
        };
        let first = answer_once(&answers, &request, &step, &reader, writer.as_ref(), &clock);
        let second = answer_once(&answers, &request, &step, &reader, writer.as_ref(), &clock);
        let (first, second) = tokio::join!(first, second);
        // one of them answers; the other is refused as a replay, never sent twice
        assert!(
            first.is_typed() ^ second.is_typed(),
            "{first:?} / {second:?}"
        );
        let refused = if first.is_typed() { second } else { first };
        assert_not_typed(&refused, ScopeErrorCode::RequestConflict);
    }

    #[tokio::test]
    async fn a_caller_that_left_after_the_first_key_gets_an_unknown_outcome() {
        // A key that may already have been pressed cannot be un-pressed: the answer is held, not
        // silently reported as nothing. pi's row 2 plans two moves and an Enter.
        let prompt = detect_reference_prompt("pi", PI_DIALOG).expect("a pi dialog");
        let target = target("sess-1");
        let writer = RecordingWriter::new();
        let clock = ManualClock::default();
        let step = SharedStep::default();
        let reader = ScriptedScreen::one(PI_DIALOG);
        let answers = ReferencePromptAnswers::new();
        let payload = payload(&prompt.id, REVISION, option(2));
        // the read, then the first key, then the caller is gone
        let calls = AtomicUsize::new(0);
        let alive_fn = move || calls.fetch_add(1, Ordering::SeqCst) < 2;
        let request = ReferenceAnswerRequest {
            target: &target,
            request_id: "req-1",
            agent: &prompt.agent,
            payload: &payload,
            session: ReferencePromptSession::default(),
            authorize: &allow(),
            alive: &alive_fn,
        };
        let outcome = answer_once(&answers, &request, &step, &reader, &writer, &clock).await;
        match &outcome {
            ReferenceInputOutcome::OutcomeUnknown { code, .. } => {
                assert_eq!(code, REFERENCE_OUTCOME_UNKNOWN_CODE);
                assert_eq!(
                    writer.text(),
                    vec!["\u{1b}[B".to_string()],
                    "the key that went out is the one the plan sent before the caller left"
                );
            }
            other => panic!("a key already sent is held as unknown, got {other:?}"),
        }
    }

    #[test]
    fn the_codex_row_key_is_read_from_the_screens_own_footer() {
        // The pinned reader finds the last line whose own footer names a key: a screen whose
        // footer is the list's own reads it, and one with nothing after it reads nothing.
        assert_eq!(
            codex_row_key_on_screen(CODEX_MODEL_LIST).map(|step| keys_of(&step)),
            Some(vec!["enter".to_string()])
        );
        assert!(codex_row_key_on_screen("$ cargo test\n").is_none());
        // a footer that offers the session pick is typed, never an Enter
        assert_eq!(
            codex_row_key_on_screen("  1. GPT-6.1-Sol (default)\n\u{276f} 2. Medium\n\n  enter default · s session · esc back\n")
                .map(|step| step.text),
            Some(Some("s".to_string()))
        );
    }

    #[tokio::test]
    async fn the_real_queue_adapter_shares_the_step_submit_and_stop_take() {
        // The adapter the route layer wires: one ReferenceInputQueue, the step submit and Stop
        // take. The submit holds that step across its paste-Enter gap, so the answer cannot land
        // inside it.
        let prompt = detect_reference_prompt("claude", CLAUDE_QUESTION).expect("a claude card");
        let target = target("sess-1");
        let queue = ReferenceInputQueue::new();
        let step = ReferenceQueueStep::new(&queue);
        let writer = Arc::new(RecordingWriter::new());
        let clock = ManualClock::default();
        let reader = claude_answered_on_row_two();
        let answers = ReferencePromptAnswers::new();
        let payload = payload(&prompt.id, REVISION, option(1));

        let submit_payload = ReferenceSubmitPayload {
            text: "hello".to_string(),
            attachment_ids: vec![],
            origin: ReferenceSubmitOrigin::Chat,
        };
        let submit_request = ReferenceSubmitRequest {
            target: &target,
            request_id: "submit-1",
            payload: &submit_payload,
            bracketed_paste: &|| false,
            pasted_images: &[],
            blocked_prompt: None,
            arrived_at_ms: clock.now(),
            last_typed_at_ms: None,
            authorize: &allow(),
        };
        let request = ReferenceAnswerRequest {
            target: &target,
            request_id: "req-1",
            agent: &prompt.agent,
            payload: &payload,
            session: ReferencePromptSession::default(),
            authorize: &allow(),
            alive: &alive(),
        };
        let submitted = queue.submit(&submit_request, writer.as_ref(), &clock);
        let answered = answer_once(&answers, &request, &step, &reader, writer.as_ref(), &clock);
        let (submitted, answered) = tokio::join!(submitted, answered);
        assert!(submitted.is_typed(), "{submitted:?}");
        assert!(answered.is_typed(), "{answered:?}");
        let log = writer.text();
        assert_eq!(log.first().map(String::as_str), Some("hello"));
        assert_eq!(
            log.get(1).map(String::as_str),
            Some("\r"),
            "the answer waits for the message's own Enter: {log:?}"
        );
        assert_eq!(
            log.len(),
            4,
            "the submit's paste and Enter, then the answer's two keys: {log:?}"
        );
    }
}
