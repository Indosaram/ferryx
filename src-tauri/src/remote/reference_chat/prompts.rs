//! Prompt detection and answering over the original pane (plan task 9).
//!
//! Ported from `devswha/herdr-web-ui` @ `54e5a1f67090cb09552d182e7e30dd0ecc314918` (MIT, see
//! `docs/chat/HERDR_LICENSE`). Upstream anchors read at the pinned revision:
//!
//! | Upstream | What this module ports |
//! |---|---|
//! | `server/prompt.ts:1931-1953` (`parsePrompt`) | the five-family chain: one arm per registry id, and the first candidate whose own tail still ends the screen |
//! | `server/prompt.ts:115228` (`answerKeys`, `parsedByPublicPrompt`) | the private card an answer is planned from, and the refusal for an id no detector produced |
//! | `server/prompt.ts:153286` (the answer route) | the fresh read, the card-id check, the folded-form opening and the single-use asking |
//! | `server/prompt.ts:1443` (`codexModelRowKey`) | a Codex model list's own key, read off the screen the answer was planned against |
//! | `server/prompt.ts:2677`, `:1474` (`openQueue`) | `alt+up` opens OmO's folded form, and the form the screen then shows is read and verified again before any answer text |
//! | `server/herdr/client.ts` (`pane.send_keys`) | the key names the plans carry |
//!
//! Frozen contract: `docs/chat/herdr-port-contract.md` §5 (answer: single use, fresh screen)
//! and §6 ([detect_reference_prompt], [reference_answer_keys]).
//!
//! ## What this module is, and is not
//!
//! * It detects the reference's five prompt families on a screen and answers one. It reads no
//!   pane itself: the screen comes from the screen lane's `snapshot_reference_screen`, handed
//!   in through [ReferenceAnswerScreenReader].
//! * It writes nothing but bytes, and only through [ReferenceInputWriter]. There is no signal,
//!   no resize, no process and no provider call anywhere in this file.
//! * It performs no authorization policy of its own: whether a caller may mutate is the route
//!   layer's decision, handed in as the authorize callback, asked before the read and again
//!   before the first key.
//! * It never guesses an outcome. A key that was dispatched and could not be confirmed is
//!   [ReferenceInputOutcome::OutcomeUnknown], and is never replayed automatically.
//!
//! ## The ordering rule, and the step this lane shares
//!
//! Submit, Stop and prompt answers take **one step per target**, so a Stop tapped right after
//! Send cannot land between a message's text and its Enter, and an answer cannot land between
//! another answer's moves and its Enter. [ReferenceInputQueue] owns that step for submit and
//! Stop and exposes it as `run_under_step`; [ReferenceQueueStep] is the adapter that hands the
//! answer route that same one queue instance, so all three share the step.
//!
//! A route that answers prompts must **not** invent a mutex of its own: a second lock would race
//! the submit/Stop transaction it has to be ordered against, which is the whole point of this
//! section. The route layer constructs one queue and one adapter over it and runs submit, Stop
//! and answers through that one queue:
//!
//! ```ignore
//! let queue = ReferenceInputQueue::new();
//! let step = ReferenceQueueStep::new(&queue);
//! // submit/Stop: queue.submit(..), queue.stop(..)
//! // answer:      answers.answer(&request, &step, &screen, &writer, &clock)
//! ```
//!
//! ## What `NotTyped` means on this route
//!
//! [ReferenceInputOutcome::NotTyped] is the answer route's "none of the **answer's** keys went
//! out", which is the same promise submit and Stop make. It is produced only before any key is
//! dispatched, so the caller may read the screen and answer again; whether it should is the
//! error's own `retryable` flag.
//!
//! Once a key has been sent, every later refusal is [ReferenceInputOutcome::OutcomeUnknown]
//! instead. That includes opening a folded OmO form with `alt+up`: if the form then fails to
//! appear, or the answer fails after it opened, the open key has already reached the pane, so the
//! refusal is `OutcomeUnknown` and carries [REFERENCE_PROMPT_FOLDED_FORM_MESSAGE] when the form is
//! what did not open. Nothing after a dispatched key may be retried automatically.
//!
//! ## The row is verified before the confirming key
//!
//! An answer's plan is split into its leading arrow `moves`, the `commit` that acts on the row
//! the highlight then stands on, and what follows it. After the moves, and still inside the pane's
//! step, the screen is read again every [REFERENCE_PROMPT_CARET_POLL_MS] for up to
//! [REFERENCE_PROMPT_CARET_BUDGET_MS] on the transaction's clock: the commit goes out only once the
//! same asking (occurrence id, text and options) shows the planned row highlighted. A move the
//! pane swallowed, a card that left or was replaced, or a revoke withholds the commit and reports
//! the moves that went out as [ReferenceInputOutcome::OutcomeUnknown]; the commit is never retried.
//! A card whose highlight is not drawn in text ([ScreenPromptCard::selected_index] `None`) is not
//! walked at all: such an answer is refused with [REFERENCE_PROMPT_CARET_UNSUPPORTED_CODE] before
//! any key.
//!
//! ## The one part of this port the pinned JS does not pin
//!
//! Upstream names keys and hands the names to herdr's own `pane.send_keys` RPC, so the
//! name-to-byte mapping lives in herdr's binary, not in the pinned JavaScript. Ferryx's writer
//! takes bytes, so [reference_key_bytes] carries the conventional terminal encodings for the
//! names the five families plan, and refuses a name it does not carry rather than guessing.
//! `alt+up`/`alt+down` are the ESC-prefixed forms and `ctrl+k`/`ctrl+u` the control
//! bytes: an integrator verifying against a live herdr should confirm those four.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
use std::sync::{Arc, Mutex, OnceLock};

use futures_util::future::BoxFuture;
use regex::Regex;
use sha2::{Digest, Sha256};

use crate::remote::state::RemoteGatewayState;
use crate::scoped_contracts::{DeliveryReceipt, DeliveryStage, ScopeError, ScopeErrorCode};

use super::input::{
    answer_record_key, reference_fingerprint, Claim, ReferenceDraftGateOutcome,
    ReferenceInputClock, ReferenceInputOutcome, ReferenceInputQueue, ReferenceInputRecords,
    ReferenceInputWriter, RefusalCode, SettleOnDrop, REFERENCE_CALLER_GONE_MESSAGE,
    REFERENCE_REQUEST_CONFLICT_MESSAGE, REFERENCE_REQUEST_IN_FLIGHT_MESSAGE,
};
use super::prompt_claude::{parse_claude_prompt, plan_claude_answer, ClaudePrompt};
use super::prompt_codex::{
    codex_model_row_key, parse_reference_codex_prompt, plan_reference_codex_answer,
    ReferenceCodexAnswerStep, ReferenceCodexPrompt, ReferenceCodexResponder,
};
use super::prompt_omo::{
    omo_answer_plan, omo_card_for_screen, omo_form_is_trusted, omo_form_on_screen, omo_reads_forms,
    open_omo_asks, pending_omo_ask, OmoCard, OmoResponder, REFERENCE_OMO_OPEN_FORM_KEY,
};
use super::prompt_omp::{detect_omp_prompt_card, remember_omp_prompt, OmpPromptCard};
use super::prompt_pi::{
    parse_pi_prompt, parse_pi_prompt_after_moves, pi_answer_error_code, pi_prompt_content_id,
    pi_prompt_cursor, plan_pi_answer, PI_AGENT,
};
use super::types::{
    reference_draft_key, ReferenceKeyStep, ReferencePrompt, ReferencePromptAnswer,
    ReferencePromptAnswerPayload, ReferencePromptDetector, ReferencePromptKind,
    ReferencePromptOption, ReferenceScreenSnapshot, ReferenceTargetRef,
    REFERENCE_OUTCOME_UNKNOWN_CODE,
};

// ---------------------------------------------------------------------------------------------
// The chain's constants
// ---------------------------------------------------------------------------------------------

/// The registry id the OmO arm runs for. Upstream's arm is `agent === "omo" || agent === ""`,
/// with a fall-through from the `pi` and `claude` arms.
pub const REFERENCE_OMO_AGENT: &str = "omo";

/// How many detected cards this module remembers for their answers.
///
/// Bounded and process-local, like the OmO and OMP lanes' own registries: a card that fell out
/// of it cannot authorize a guessed answer, because [reference_answer_keys] refuses an id it
/// does not hold.
pub const REFERENCE_PROMPT_CARD_LIMIT: usize = 256;

/// How many answered cards the single-use ledger remembers.
pub const REFERENCE_ANSWER_LEDGER_LIMIT: usize = 256;

/// How long an answer waits for a folded form to open, or for the screen to show the card's own
/// menu (upstream `SETTLE_MS`, `server/prompt.ts:149087`).
pub const REFERENCE_PROMPT_SETTLE_MS: u64 = 1_500;

/// How long between two reads while waiting for a folded form to open (upstream's inner poll).
pub const REFERENCE_PROMPT_OPEN_POLL_MS: u64 = 50;

/// The gap between two of an answer's keys (upstream's inter-step wait).
pub const REFERENCE_PROMPT_STEP_GAP_MS: u64 = 30;

/// How long between two reads while waiting for an answer's moves to land on the planned row.
pub const REFERENCE_PROMPT_CARET_POLL_MS: u64 = 20;

/// How long an answer waits, after its moves, for the screen to show the planned row highlighted
/// on the same card before it gives up without sending the confirming key.
pub const REFERENCE_PROMPT_CARET_BUDGET_MS: u64 = 600;

/// How many reads, each of a distinct screen revision, must miss a card nobody answered before
/// the pane stops counting it as waiting. A redraw that drops the dialog for a frame or two is not
/// the agent moving on, and re-reading one unchanged frame is never more than one miss.
pub const DIALOG_CLEAR_MISSES: u8 = 5;

/// The refusal code of an answer that would move a highlight the screen does not draw in text.
pub const REFERENCE_PROMPT_CARET_UNSUPPORTED_CODE: &str = "CARET_VERIFICATION_UNSUPPORTED";

/// An answer whose moves could not be verified, because the card's highlighted row cannot be read
/// off the screen (it is drawn in color only).
pub const REFERENCE_PROMPT_CARET_UNSUPPORTED_MESSAGE: &str =
    "this prompt's highlighted row cannot be read off the screen, so an answer that moves it \
     cannot be verified; nothing was sent";

/// The moves were sent and the screen never showed the planned row highlighted on the same card.
pub const REFERENCE_PROMPT_CARET_MISMATCH_MESSAGE: &str =
    "the highlighted row is not the row the answer's moves were planned to reach";

/// Another card took the screen while the answer was being keyed in.
pub const REFERENCE_PROMPT_REPLACED_MESSAGE: &str =
    "another prompt replaced the one being answered";

/// The answer named no card this module detected (upstream's `InvalidAnswer` wording,
/// `server/prompt.ts`: "The prompt was not produced by parseInteractivePrompt.").
pub const REFERENCE_PROMPT_UNKNOWN_CARD_MESSAGE: &str =
    "The prompt was not produced by parseInteractivePrompt.";

/// The screen is not the screen the card was rendered from.
pub const REFERENCE_PROMPT_STALE_SCREEN_MESSAGE: &str =
    "the screen changed since the card was read; nothing was sent";

/// The same card was already answered.
pub const REFERENCE_PROMPT_REPLAYED_ANSWER_MESSAGE: &str =
    "this answer was already sent; nothing was sent again";

/// The pane's history could not be reconstructed, so no revision can be trusted.
pub const REFERENCE_PROMPT_GAP_MESSAGE: &str =
    "the pane's screen could not be reconstructed in full; nothing was sent";

/// The pane's screen could not be read at all.
pub const REFERENCE_PROMPT_UNREADABLE_MESSAGE: &str = "the pane's screen could not be read";

/// The answer does not fit the card the screen shows.
pub const REFERENCE_PROMPT_INVALID_ANSWER_MESSAGE: &str =
    "the answer does not fit the prompt the screen shows; nothing was sent";

/// The answer planned no key at all.
pub const REFERENCE_PROMPT_EMPTY_PLAN_MESSAGE: &str = "the answer planned no key; nothing was sent";

/// A planned key this reader cannot send.
pub const REFERENCE_PROMPT_UNKNOWN_KEY_MESSAGE: &str =
    "the answer names a key this reader cannot send";

/// A folded OmO form that did not open. The open key itself did go out.
pub const REFERENCE_PROMPT_FOLDED_FORM_MESSAGE: &str =
    "the folded form did not open; only its open key was sent, and no answer key";

/// Upstream's own wording for an answer that is not exactly one shape (`answerKeys`).
pub const REFERENCE_PROMPT_ONE_ANSWER_MESSAGE: &str = "Exactly one answer is required.";

/// How many lines a footer may wrap onto (the codex lane's `wrapped` span).
const CODEX_FOOTER_SPAN: usize = 3;

// ---------------------------------------------------------------------------------------------
// The five families
// ---------------------------------------------------------------------------------------------

/// One of the reference's five prompt families.
///
/// The families after [Self::Omo] are Ferryx's own screen readers for agents the reference does
/// not name. Each reads only the screens captured live for its agent (or, where no live capture
/// exists, the agent's installed source), and each answers through a [ScreenPromptCard].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ReferencePromptFamily {
    Claude,
    Codex,
    Omo,
    Omp,
    Pi,
    Opencode,
    Copilot,
    Cline,
    Crush,
    Grok,
    Aider,
    Kimi,
    Gjc,
    Cursor,
}

impl ReferencePromptFamily {
    /// Every family, in the order the reference's `parsePrompt` reaches the arms.
    pub const ALL: [Self; 14] = [
        Self::Codex,
        Self::Omp,
        Self::Claude,
        Self::Pi,
        Self::Omo,
        Self::Opencode,
        Self::Copilot,
        Self::Cline,
        Self::Crush,
        Self::Grok,
        Self::Aider,
        Self::Kimi,
        Self::Gjc,
        Self::Cursor,
    ];

    /// The registry id this family's arm runs for.
    pub fn agent(self) -> &'static str {
        match self {
            Self::Claude => super::prompt_claude::REFERENCE_CLAUDE_AGENT,
            Self::Codex => super::prompt_codex::REFERENCE_CODEX_AGENT,
            Self::Omo => REFERENCE_OMO_AGENT,
            Self::Omp => super::prompt_omp::OMP_AGENT_ID,
            Self::Pi => PI_AGENT,
            Self::Opencode => super::prompt_opencode::REFERENCE_OPENCODE_AGENT,
            Self::Copilot => super::prompt_copilot::REFERENCE_COPILOT_AGENT,
            Self::Cline => super::prompt_cline::REFERENCE_CLINE_AGENT,
            Self::Crush => super::prompt_crush::REFERENCE_CRUSH_AGENT,
            Self::Grok => super::prompt_grok::REFERENCE_GROK_AGENT,
            Self::Aider => super::prompt_aider::REFERENCE_AIDER_AGENT,
            Self::Kimi => super::prompt_kimi::REFERENCE_KIMI_AGENT,
            Self::Gjc => super::prompt_gjc::REFERENCE_GJC_AGENT,
            Self::Cursor => super::prompt_cursor::REFERENCE_CURSOR_AGENT,
        }
    }

    /// The frozen detector this family ships, in task 1's [ReferencePromptDetector] shape.
    ///
    /// These are the families' own entry points; the dispatcher reaches them through
    /// [detect_reference_prompt], which holds the private card each answer is planned from.
    pub fn detector(self) -> ReferencePromptDetector {
        match self {
            Self::Claude => super::prompt_claude::detect_reference_claude_prompt,
            Self::Codex => super::prompt_codex::detect_reference_codex_prompt,
            Self::Omo => super::prompt_omo::detect_reference_omo_prompt,
            Self::Omp => super::prompt_omp::detect_omp_prompt,
            Self::Pi => super::prompt_pi::parse_pi_prompt,
            Self::Opencode => super::prompt_opencode::detect_reference_opencode_prompt,
            Self::Copilot => super::prompt_copilot::detect_reference_copilot_prompt,
            Self::Cline => super::prompt_cline::detect_reference_cline_prompt,
            Self::Crush => super::prompt_crush::detect_reference_crush_prompt,
            Self::Grok => super::prompt_grok::detect_reference_grok_prompt,
            Self::Aider => super::prompt_aider::detect_reference_aider_prompt,
            Self::Kimi => super::prompt_kimi::detect_reference_kimi_prompt,
            Self::Gjc => super::prompt_gjc::detect_reference_gjc_prompt,
            Self::Cursor => super::prompt_cursor::detect_reference_cursor_prompt,
        }
    }

    /// The screen reader of a family answered through a [ScreenPromptCard], if it is one.
    fn screen_reader(self) -> Option<fn(&str) -> Option<ScreenPromptCard>> {
        let reader: fn(&str) -> Option<ScreenPromptCard> = match self {
            Self::Opencode => super::prompt_opencode::parse_opencode_prompt,
            Self::Copilot => super::prompt_copilot::parse_copilot_prompt,
            Self::Cline => super::prompt_cline::parse_cline_prompt,
            Self::Crush => super::prompt_crush::parse_crush_prompt,
            Self::Grok => super::prompt_grok::parse_grok_prompt,
            Self::Aider => super::prompt_aider::parse_aider_prompt,
            Self::Kimi => super::prompt_kimi::parse_kimi_prompt,
            Self::Gjc => super::prompt_gjc::parse_gjc_prompt,
            Self::Cursor => super::prompt_cursor::parse_cursor_prompt,
            Self::Claude | Self::Codex | Self::Omo | Self::Omp | Self::Pi => return None,
        };
        Some(reader)
    }

    /// Does this family read a card on a pane this agent names?
    ///
    /// The OmO arm runs for `omo`, for a pane with no agent, and — after the family's own
    /// readers — for `pi` and `claude`, which herdr names an OmO pane while it waits.
    /// The cursor arm also runs for its launcher name `cursor-agent`.
    pub fn reads_agent(self, agent: &str) -> bool {
        match self {
            Self::Omo => omo_reads_forms(agent),
            Self::Cursor => super::prompt_cursor::cursor_reads_agent(agent),
            other => agent == other.agent(),
        }
    }

    /// The family whose arm of the chain runs for this agent, when one does.
    pub fn of_agent(agent: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|family| !matches!(family, Self::Omo) && family.reads_agent(agent))
            .or_else(|| Self::Omo.reads_agent(agent).then_some(Self::Omo))
    }
}

/// Compile-time proof that every family ships the frozen detector shape (§6).
const _: [ReferencePromptDetector; 14] = [
    super::prompt_claude::detect_reference_claude_prompt,
    super::prompt_codex::detect_reference_codex_prompt,
    super::prompt_omo::detect_reference_omo_prompt,
    super::prompt_omp::detect_omp_prompt,
    super::prompt_pi::parse_pi_prompt,
    super::prompt_opencode::detect_reference_opencode_prompt,
    super::prompt_copilot::detect_reference_copilot_prompt,
    super::prompt_cline::detect_reference_cline_prompt,
    super::prompt_crush::detect_reference_crush_prompt,
    super::prompt_grok::detect_reference_grok_prompt,
    super::prompt_aider::detect_reference_aider_prompt,
    super::prompt_kimi::detect_reference_kimi_prompt,
    super::prompt_gjc::detect_reference_gjc_prompt,
    super::prompt_cursor::detect_reference_cursor_prompt,
];

// ---------------------------------------------------------------------------------------------
// The screen card: one menu read off the screen, with each option's own evidenced keys
// ---------------------------------------------------------------------------------------------

/// A prompt read off an agent's screen, with the keys that answer each option.
///
/// The families Ferryx reads itself (every family after [ReferencePromptFamily::Omo]) answer an
/// option with the keys their agent's own UI takes, as measured on a live pane or read from the
/// agent's shipped source. An option whose keys are not evidenced carries `None`: the card still
/// shows it, and an answer that picks it is refused rather than guessed.
#[derive(Debug, Clone, PartialEq)]
pub struct ScreenPromptCard {
    pub family: ReferencePromptFamily,
    pub prompt: ReferencePrompt,
    /// One entry per option, in the option order.
    pub option_keys: Vec<Option<Vec<ReferenceKeyStep>>>,
    /// The steps before and after a typed answer, when the prompt takes one.
    pub custom_keys: Option<(Vec<ReferenceKeyStep>, Vec<ReferenceKeyStep>)>,
    /// The option row the screen draws highlighted (`❯`, `→`, `(●)`), or `None` for a card whose
    /// highlight is color only or that has no highlight at all. An answer that moves a highlight
    /// this reader cannot see is refused, never confirmed on a guessed row.
    pub selected_index: Option<usize>,
}

impl ScreenPromptCard {
    /// A card whose id names what the prompt says (never its cursor), like every other family.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        family: ReferencePromptFamily,
        kind: ReferencePromptKind,
        title: String,
        question: String,
        body: Option<String>,
        labels: Vec<String>,
        option_keys: Vec<Option<Vec<ReferenceKeyStep>>>,
        custom_keys: Option<(Vec<ReferenceKeyStep>, Vec<ReferenceKeyStep>)>,
        selected_index: Option<usize>,
    ) -> Self {
        let custom_option_index = custom_keys.as_ref().map(|_| labels.len() as u32);
        let payload = serde_json::json!({
            "agent": family.agent(),
            "kind": kind,
            "title": title,
            "question": question,
            "body": body,
            "options": labels,
            "custom_option_index": custom_option_index,
        });
        let digest = Sha256::digest(payload.to_string().as_bytes());
        let mut id: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
        id.truncate(12);
        Self {
            family,
            prompt: ReferencePrompt {
                id,
                agent: family.agent().to_string(),
                kind,
                title,
                question,
                body,
                options: labels
                    .into_iter()
                    .map(|label| ReferencePromptOption {
                        label,
                        description: None,
                    })
                    .collect(),
                multi_select: false,
                custom_option_index,
                queued: None,
                steps: Vec::new(),
                fallback: None,
                answer_status: None,
            },
            option_keys,
            custom_keys,
            selected_index,
        }
    }

    /// The keys that answer this card: one option, or a typed answer where the prompt takes one.
    pub fn answer_steps(
        &self,
        answer: &ReferencePromptAnswer,
    ) -> Result<Vec<ReferenceKeyStep>, ScopeErrorCode> {
        if !answer.is_single_choice() || answer.option_indices.is_some() {
            // None of these readers reads a multiple choice.
            return Err(ScopeErrorCode::InvalidRequest);
        }
        if let Some(text) = answer.custom_text.as_deref() {
            let text = text.trim();
            let Some((before, after)) = self.custom_keys.as_ref() else {
                return Err(ScopeErrorCode::Unsupported);
            };
            if text.is_empty() {
                return Err(ScopeErrorCode::Unsupported);
            }
            let mut steps = before.clone();
            steps.push(ReferenceKeyStep::typed(text));
            steps.extend(after.iter().cloned());
            return Ok(steps);
        }
        let index = answer.option_index.ok_or(ScopeErrorCode::InvalidRequest)? as usize;
        match self.option_keys.get(index) {
            Some(Some(keys)) => Ok(keys.clone()),
            Some(None) => Err(ScopeErrorCode::Unsupported),
            None => Err(ScopeErrorCode::InvalidRequest),
        }
    }
}

/// One named key per step: the moves from row `from` to row `to`.
pub(super) fn screen_row_moves(from: usize, to: usize) -> Vec<ReferenceKeyStep> {
    let key = if to > from { "down" } else { "up" };
    (0..from.abs_diff(to))
        .map(|_| ReferenceKeyStep::keys([key]))
        .collect()
}

/// Every line of the screen with its escape sequences off, nothing else changed.
pub(super) fn raw_screen_lines(screen: &str) -> Vec<String> {
    screen_lines(screen)
}

/// A line without its escape sequences and without every box side bar (`│`, `┃`) and space at
/// either end, so a row of a box nested in another box reads as its own text.
pub(super) fn strip_box_bars(raw: &str) -> String {
    re_ansi()
        .replace_all(raw, "")
        .trim_matches(|c: char| c == '│' || c == '┃' || c.is_whitespace())
        .to_string()
}

/// The screen's lines with every box side bar off, blanks and rules dropped.
pub(super) fn bare_screen_lines(screen: &str) -> Vec<String> {
    screen_lines(screen)
        .iter()
        .map(|line| strip_box_bars(line))
        .filter(|line| !line.is_empty() && !is_screen_divider(line))
        .collect()
}

// ---------------------------------------------------------------------------------------------
// The private card each answer is planned from
// ---------------------------------------------------------------------------------------------

/// A detected card's private state: what an answer needs and the public card does not carry.
///
/// Upstream keeps this beside the public prompt in `parsedByPublicPrompt` and refuses an answer
/// for a prompt it did not itself parse. The OmO, OMP and Pi lanes keep their own state in their
/// own registries; this one holds the claude and codex cards (no module keeps those), and the
/// OmO card, whose responder tells a folded widget from an open form.
#[derive(Debug, Clone, PartialEq)]
pub enum ReferencePromptCard {
    Claude(ClaudePrompt),
    Codex(ReferenceCodexPrompt),
    Omo(OmoCard),
    Omp(OmpPromptCard),
    /// pi keeps its cursor inside the prompt id (`pi_prompt_cursor`), so the state this module
    /// holds for it is only the card it was detected from.
    Pi(ReferencePrompt),
    /// A family Ferryx reads off the screen itself, with each option's own keys.
    Screen(ScreenPromptCard),
}

impl ReferencePromptCard {
    /// The family this card came from.
    pub fn family(&self) -> ReferencePromptFamily {
        match self {
            Self::Claude(_) => ReferencePromptFamily::Claude,
            Self::Codex(_) => ReferencePromptFamily::Codex,
            Self::Omo(_) => ReferencePromptFamily::Omo,
            Self::Omp(_) => ReferencePromptFamily::Omp,
            Self::Pi(_) => ReferencePromptFamily::Pi,
            Self::Screen(card) => card.family,
        }
    }

    /// The public card a client renders and an answer names.
    pub fn prompt(&self) -> &ReferencePrompt {
        match self {
            Self::Claude(parsed) => &parsed.prompt,
            Self::Codex(parsed) => &parsed.prompt,
            Self::Omo(card) => &card.prompt,
            Self::Omp(card) => &card.prompt,
            Self::Pi(prompt) => prompt,
            Self::Screen(card) => &card.prompt,
        }
    }

    /// The option row the screen showed highlighted when this card was read, when the family
    /// draws that row in text. An answer's moves are verified against it before its Enter.
    pub fn selected_index(&self) -> Option<usize> {
        match self {
            Self::Claude(parsed) => Some(parsed.selected_index),
            Self::Codex(parsed) => parsed.caret(),
            Self::Omo(card) => card.selected_index,
            Self::Omp(card) => Some(card.selected_index),
            Self::Pi(prompt) => pi_prompt_cursor(&prompt.id),
            Self::Screen(card) => card.selected_index,
        }
    }

    /// Is this the folded widget OmO draws over its input box, rather than the open form?
    ///
    /// The folded card is not answerable where it stands: the route opens the form with its own
    /// key and answers what the screen then shows.
    pub fn is_folded_omo(&self) -> bool {
        matches!(self, Self::Omo(card) if card.responder == OmoResponder::Pending)
    }
}

/// What the caller read about the pane's own session, beyond its screen.
///
/// The OmO family's forms carry their own text in the session's `ask_user_question` calls, so
/// its arm is the one that needs this. A caller that read no session passes nothing and the
/// screen-only forms are still detected.
#[derive(Debug, Default, Clone, Copy)]
pub struct ReferencePromptSession<'a> {
    /// The pane's session JSONL, when the caller read it.
    pub session_jsonl: Option<&'a str>,
    /// The pane's status as the caller observed it. A pane herdr names `claude` is OmO's only
    /// while it is blocked (`omo_form_is_trusted`).
    pub agent_status: Option<&'a str>,
}

#[derive(Debug, Default)]
struct ReferencePromptRegistry {
    order: VecDeque<String>,
    cards: HashMap<String, ReferencePromptCard>,
}

fn reference_prompt_registry() -> &'static Mutex<ReferencePromptRegistry> {
    static REGISTRY: OnceLock<Mutex<ReferencePromptRegistry>> = OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(ReferencePromptRegistry::default()))
}

/// Remember a detected card so [reference_answer_keys] can plan an answer for it.
///
/// Bounded: the oldest card is dropped once [REFERENCE_PROMPT_CARD_LIMIT] are held, and a card
/// that is gone cannot authorize an answer.
pub fn remember_reference_prompt_card(card: &ReferencePromptCard) {
    let id = card.prompt().id.clone();
    let Ok(mut registry) = reference_prompt_registry().lock() else {
        return;
    };
    if !registry.cards.contains_key(&id) {
        if registry.order.len() >= REFERENCE_PROMPT_CARD_LIMIT {
            if let Some(oldest) = registry.order.pop_front() {
                registry.cards.remove(&oldest);
            }
        }
        registry.order.push_back(id.clone());
    }
    registry.cards.insert(id, card.clone());
}

/// The card this module detected for a prompt id, if it still holds it.
pub fn reference_prompt_card(prompt_id: &str) -> Option<ReferencePromptCard> {
    let content = reference_prompt_content_id(prompt_id);
    reference_prompt_registry()
        .lock()
        .ok()?
        .cards
        .get(content)
        .cloned()
}

// ---------------------------------------------------------------------------------------------
// Occurrences: one asking of a card on one pane
// ---------------------------------------------------------------------------------------------

/// Separates a card's content id from the occurrence number its public id carries.
pub const REFERENCE_PROMPT_OCCURRENCE_SEPARATOR: char = '~';

/// How many panes the occurrence ledger remembers; the oldest is forgotten first.
const REFERENCE_PROMPT_OCCURRENCE_SESSIONS: usize = 256;
/// How many distinct cards one pane remembers before the ones it is not showing are dropped.
const REFERENCE_PROMPT_OCCURRENCE_CARDS: usize = 64;

#[derive(Debug, Default)]
struct ReferencePromptOccurrence {
    number: u64,
    /// The screen revision this occurrence was answered on through Ferryx, if it was.
    answered_on: Option<String>,
    /// Whether a reader without the pane's session record has seen this card. Only such a card
    /// can be judged gone by that reader: it is blind to the cards that need the session (OmO).
    seen_blind: bool,
}

#[derive(Debug, Default)]
struct ReferencePaneOccurrences {
    /// The content id of the card a reading last found on this pane.
    showing: Option<String>,
    /// Whether a full reader put `showing` there. A screen-only reader names some cards under
    /// another id (an OmO form without its session call), so it never replaces such a card.
    showing_full: bool,
    /// How many distinct screen revisions have read the pane without `showing` since a reading
    /// last found it. A card nobody answered stays `showing` until [DIALOG_CLEAR_MISSES] of them.
    misses: u8,
    /// The revision the last counted miss was read on, so one unchanged frame read again is not
    /// counted twice.
    last_miss_revision: Option<String>,
    cards: HashMap<String, ReferencePromptOccurrence>,
}

impl ReferencePaneOccurrences {
    /// A reading found a card on the pane: no miss run is in progress.
    fn found(&mut self) {
        self.misses = 0;
        self.last_miss_revision = None;
    }

    /// A reading of `screen_revision` did not find `showing`. Returns whether the card is gone.
    ///
    /// A card answered through Ferryx was settled by that answer, so the first distinct screen
    /// without it ends it. A card still waiting for an answer ends only after
    /// [DIALOG_CLEAR_MISSES] distinct revisions miss it: a redraw that drops a dialog for a frame
    /// is not the agent moving on, and the same frame read again is never a second miss.
    fn missed(&mut self, screen_revision: &str, answered: bool) -> bool {
        if self.last_miss_revision.as_deref() != Some(screen_revision) {
            self.last_miss_revision = Some(screen_revision.to_string());
            self.misses = self.misses.saturating_add(1);
        }
        let needed = if answered { 1 } else { DIALOG_CLEAR_MISSES };
        self.misses >= needed
    }
}

#[derive(Debug, Default)]
struct ReferenceOccurrenceLedger {
    order: VecDeque<String>,
    panes: HashMap<String, ReferencePaneOccurrences>,
}

impl ReferenceOccurrenceLedger {
    fn pane(&mut self, session: &str) -> &mut ReferencePaneOccurrences {
        if !self.panes.contains_key(session) {
            self.order.push_back(session.to_string());
            while self.order.len() > REFERENCE_PROMPT_OCCURRENCE_SESSIONS {
                if let Some(oldest) = self.order.pop_front() {
                    self.panes.remove(&oldest);
                }
            }
        }
        self.panes.entry(session.to_string()).or_default()
    }
}

fn reference_occurrence_ledger() -> &'static Mutex<ReferenceOccurrenceLedger> {
    static LEDGER: OnceLock<Mutex<ReferenceOccurrenceLedger>> = OnceLock::new();
    LEDGER.get_or_init(|| Mutex::new(ReferenceOccurrenceLedger::default()))
}

/// The content part of a public prompt id: the id the detectors and card registries use.
pub fn reference_prompt_content_id(prompt_id: &str) -> &str {
    match prompt_id.rsplit_once(REFERENCE_PROMPT_OCCURRENCE_SEPARATOR) {
        Some((content, number)) if !content.is_empty() && number.parse::<u64>().is_ok() => content,
        _ => prompt_id,
    }
}

fn reference_prompt_occurrence_number(prompt_id: &str) -> u64 {
    prompt_id
        .rsplit_once(REFERENCE_PROMPT_OCCURRENCE_SEPARATOR)
        .and_then(|(_, number)| number.parse::<u64>().ok())
        .unwrap_or(0)
}

fn reference_prompt_public_id(content: &str, number: u64) -> String {
    if number == 0 {
        content.to_string()
    } else {
        format!("{content}{REFERENCE_PROMPT_OCCURRENCE_SEPARATOR}{number}")
    }
}

/// What a screen reader can see, for the occurrence ledger.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReferencePromptReader {
    /// Reads with the pane's session record: sees every card a detector can find.
    Full,
    /// Reads the screen alone (the background observer): blind to cards that need the session.
    ScreenOnly,
}

/// Note what one reading of `session`'s screen found, and return the public id of that card.
///
/// A card's content id is a hash of what it shows, so an agent asking the identical question
/// again would get the id of the asking that was already answered. Each asking is an occurrence:
/// the first keeps the plain content id, and once Ferryx has answered one, the next time that card
/// appears after a reading saw the pane without it (on another screen) it is `<content>~<n>`.
/// A card still on screen after its answer keeps its id, so the answer ledger refuses it again.
/// A [ReferencePromptReader::ScreenOnly] reading ends an occurrence only for a card it could see.
pub fn note_reference_prompt_occurrence(
    session: &str,
    content: Option<&str>,
    screen_revision: &str,
    reader: ReferencePromptReader,
) -> Option<String> {
    note_reference_prompt_occurrence_in(
        reference_occurrence_ledger(),
        session,
        content,
        screen_revision,
        reader,
    )
}

fn note_reference_prompt_occurrence_in(
    ledger: &Mutex<ReferenceOccurrenceLedger>,
    session: &str,
    content: Option<&str>,
    screen_revision: &str,
    reader: ReferencePromptReader,
) -> Option<String> {
    let Ok(mut ledger) = ledger.lock() else {
        return content.map(str::to_string);
    };
    let pane = ledger.pane(session);
    let Some(content) = content else {
        let showing = pane
            .showing
            .as_ref()
            .and_then(|showing| pane.cards.get(showing));
        // A screen identical to the one an answer went out on is not evidence the card left, and
        // a reader blind to this card cannot say it left.
        let still_there = showing.and_then(|card| card.answered_on.as_deref())
            == Some(screen_revision)
            || (reader == ReferencePromptReader::ScreenOnly
                && showing.is_some_and(|card| !card.seen_blind));
        if still_there {
            return None;
        }
        let Some(answered) = showing.map(|card| card.answered_on.is_some()) else {
            pane.showing = None;
            pane.found();
            return None;
        };
        if pane.missed(screen_revision, answered) {
            pane.showing = None;
            pane.found();
        }
        return None;
    };
    pane.found();
    if pane.showing.as_deref() != Some(content) {
        // A screen-only reader may see a full reader's card under its own alias: that is no
        // evidence the card changed, so it neither ends nor replaces the card a full reader owns.
        if reader == ReferencePromptReader::ScreenOnly
            && pane.showing.is_some()
            && pane.showing_full
        {
            let number = pane.cards.get(content).map_or(0, |card| card.number);
            return Some(reference_prompt_public_id(content, number));
        }
        if pane.cards.len() >= REFERENCE_PROMPT_OCCURRENCE_CARDS
            && !pane.cards.contains_key(content)
        {
            pane.cards.clear();
        }
        let card = pane.cards.entry(content.to_string()).or_default();
        if card.answered_on.take().is_some() {
            card.number += 1;
        }
        pane.showing = Some(content.to_string());
        pane.showing_full = false;
    }
    if reader == ReferencePromptReader::Full {
        pane.showing_full = true;
    }
    let card = pane.cards.entry(content.to_string()).or_default();
    if reader == ReferencePromptReader::ScreenOnly {
        card.seen_blind = true;
    }
    Some(reference_prompt_public_id(content, card.number))
}

/// [note_reference_prompt_occurrence] for a prompt a full reader detected: its id becomes the
/// public one.
pub fn reference_prompt_occurrence(
    session: &str,
    prompt: Option<ReferencePrompt>,
    screen_revision: &str,
) -> Option<ReferencePrompt> {
    reference_prompt_occurrence_in(
        reference_occurrence_ledger(),
        session,
        prompt,
        screen_revision,
    )
}

fn reference_prompt_occurrence_in(
    ledger: &Mutex<ReferenceOccurrenceLedger>,
    session: &str,
    prompt: Option<ReferencePrompt>,
    screen_revision: &str,
) -> Option<ReferencePrompt> {
    let public = note_reference_prompt_occurrence_in(
        ledger,
        session,
        prompt.as_ref().map(|prompt| prompt.id.as_str()),
        screen_revision,
        ReferencePromptReader::Full,
    );
    prompt.zip(public).map(|(mut prompt, id)| {
        prompt.id = id;
        prompt
    })
}

/// The public id `content` has on `session` now, without counting a reading.
pub fn reference_prompt_current_id(session: &str, content: &str) -> String {
    reference_prompt_current_id_in(reference_occurrence_ledger(), session, content)
}

fn reference_prompt_current_id_in(
    ledger: &Mutex<ReferenceOccurrenceLedger>,
    session: &str,
    content: &str,
) -> String {
    let number = ledger
        .lock()
        .ok()
        .and_then(|ledger| {
            ledger
                .panes
                .get(session)?
                .cards
                .get(content)
                .map(|card| card.number)
        })
        .unwrap_or(0);
    reference_prompt_public_id(content, number)
}

/// Record that this occurrence was answered through Ferryx on `screen_revision`.
fn mark_reference_prompt_answered(session: &str, prompt_id: &str, screen_revision: &str) {
    mark_reference_prompt_answered_in(
        reference_occurrence_ledger(),
        session,
        prompt_id,
        screen_revision,
    );
}

fn mark_reference_prompt_answered_in(
    ledger: &Mutex<ReferenceOccurrenceLedger>,
    session: &str,
    prompt_id: &str,
    screen_revision: &str,
) {
    let Ok(mut ledger) = ledger.lock() else {
        return;
    };
    let number = reference_prompt_occurrence_number(prompt_id);
    let pane = ledger.pane(session);
    if let Some(card) = pane.cards.get_mut(reference_prompt_content_id(prompt_id)) {
        if card.number == number {
            card.answered_on = Some(screen_revision.to_string());
        }
    }
}

/// The number `content` carries on `session`, after a retained number is adopted if it is higher.
///
/// The id only ever moves forward, and a card this process already answered is never renumbered:
/// a stale row can neither lower nor reopen an occurrence the process owns.
fn settle_reference_prompt_occurrence(
    ledger: &Mutex<ReferenceOccurrenceLedger>,
    session: &str,
    content: &str,
    retained: Option<u64>,
) -> Option<u64> {
    let Ok(mut ledger) = ledger.lock() else {
        return None;
    };
    let pane = ledger.panes.get_mut(session)?;
    if pane.showing.as_deref() != Some(content) {
        return None;
    }
    let card = pane.cards.get_mut(content)?;
    if let Some(number) = retained.filter(|number| *number > card.number) {
        if card.answered_on.is_none() {
            card.number = number;
        }
    }
    Some(card.number)
}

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
fn retained_reference_prompt_occurrence(
    journal: &crate::agent_control::pending_input::Journal,
    session_id: &str,
    content: &str,
    screen_revision: &str,
) -> Result<RetainedOccurrence, String> {
    let mut numbers: Vec<u64> = Vec::new();
    for input in journal.open_pending_inputs()? {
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
        [] => Ok(RetainedOccurrence::Absent),
        [number] => Ok(RetainedOccurrence::One(*number)),
        _ => Ok(RetainedOccurrence::Conflict),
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
/// A gateway with no machine journal (a bare gateway, or a caller predating the pending-input
/// table) behaves exactly as [reference_prompt_occurrence]: nothing durable exists to restore.
pub async fn reference_prompt_occurrence_after_restart(
    state: &Arc<RemoteGatewayState>,
    session_id: &str,
    prompt: Option<ReferencePrompt>,
    screen_revision: &str,
) -> Result<Option<ReferencePrompt>, ScopeError> {
    reference_prompt_occurrence_after_restart_in(
        reference_occurrence_ledger(),
        state,
        session_id,
        prompt,
        screen_revision,
    )
    .await
}

/// The journal is read before the ledger is touched, so a refused lookup leaves the occurrence a
/// later write would name exactly as this process found it, and no lock is held across the read.
async fn reference_prompt_occurrence_after_restart_in(
    ledger: &Mutex<ReferenceOccurrenceLedger>,
    state: &Arc<RemoteGatewayState>,
    session_id: &str,
    prompt: Option<ReferencePrompt>,
    screen_revision: &str,
) -> Result<Option<ReferencePrompt>, ScopeError> {
    let Some(services) = state.machine_services.as_ref().map(Arc::clone) else {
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
    let retained = crate::ipc::run_blocking(move || {
        retained_reference_prompt_occurrence(
            &services.workspaces.journal,
            &session,
            &lookup_content,
            &revision,
        )
        .map_err(crate::ipc::error::IpcError::internal)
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
// Detection: the five-family chain
// ---------------------------------------------------------------------------------------------

/// The card a screen makes for this agent, from the session the caller read.
///
/// The reference's own chain (`parsePrompt`): one arm per registry id, and the first candidate
/// whose own tail still ends the screen. A pane herdr names `pi` reads pi's dialogs first and
/// OmO's forms after them; one it names `claude` reads claude's cards first and OmO's forms
/// after them. Any other id reaches no arm at all — a detector must not claim a provider the
/// reference does not name.
pub fn detect_reference_prompt_card_in_session(
    agent: &str,
    screen: &str,
    session: &ReferencePromptSession<'_>,
) -> Option<ReferencePromptCard> {
    let card = detect_card(agent, screen, session)?;
    remember_reference_prompt_card(&card);
    Some(card)
}

/// The public card a screen makes for this agent, remembering its private state.
pub fn detect_reference_prompt_in_session(
    agent: &str,
    screen: &str,
    session: &ReferencePromptSession<'_>,
) -> Option<ReferencePrompt> {
    Some(
        detect_reference_prompt_card_in_session(agent, screen, session)?
            .prompt()
            .clone(),
    )
}

/// The frozen, screen-only entry point of contract §6.
///
/// Same chain, with no session read: OmO's screen-only forms are detected, and its folded
/// widget (which is matched against the session's calls) is not. A caller that has read the
/// session uses [detect_reference_prompt_in_session].
pub fn detect_reference_prompt(agent: &str, screen: &str) -> Option<ReferencePrompt> {
    detect_reference_prompt_in_session(agent, screen, &ReferencePromptSession::default())
}

fn detect_card(
    agent: &str,
    screen: &str,
    session: &ReferencePromptSession<'_>,
) -> Option<ReferencePromptCard> {
    match agent {
        _ if agent == super::prompt_codex::REFERENCE_CODEX_AGENT => {
            parse_reference_codex_prompt(screen).map(ReferencePromptCard::Codex)
        }
        _ if agent == super::prompt_omp::OMP_AGENT_ID => {
            detect_omp_prompt_card(agent, screen).map(|card| {
                // The OMP lane's planner reads its own registry, which `detect_omp_prompt_card`
                // alone does not populate: the chain remembers the card it just detected.
                remember_omp_prompt(&card);
                ReferencePromptCard::Omp(card)
            })
        }
        _ if agent == super::prompt_claude::REFERENCE_CLAUDE_AGENT => parse_claude_prompt(screen)
            .map(ReferencePromptCard::Claude)
            .or_else(|| omo_card(agent, screen, session).map(ReferencePromptCard::Omo)),
        _ if agent == PI_AGENT => parse_pi_prompt(agent, screen)
            .map(ReferencePromptCard::Pi)
            .or_else(|| omo_card(agent, screen, session).map(ReferencePromptCard::Omo)),
        _ if agent == REFERENCE_OMO_AGENT || agent.is_empty() => {
            omo_card(agent, screen, session).map(ReferencePromptCard::Omo)
        }
        // Ferryx's own screen readers: each runs only for the registry id it names.
        _ => ReferencePromptFamily::of_agent(agent)
            .and_then(ReferencePromptFamily::screen_reader)
            .and_then(|read| read(screen))
            .map(ReferencePromptCard::Screen),
    }
}

/// The OmO arm: a form on the screen, read with the session's own calls.
fn omo_card(agent: &str, screen: &str, session: &ReferencePromptSession<'_>) -> Option<OmoCard> {
    if !omo_reads_forms(agent) {
        return None;
    }
    // Upstream reads the pane's session only when the screen carries the form marker
    // (`readKnownPrompt`: `OMO_FORM_RE.test(screen)`), so a pane whose screen shows no form is
    // never answered from a call that has since been settled.
    let (ask, open) = match session.session_jsonl.filter(|_| omo_form_on_screen(screen)) {
        Some(jsonl) => (pending_omo_ask(jsonl), open_omo_asks(jsonl)),
        None => (None, Vec::new()),
    };
    omo_card_for_screen(
        agent,
        screen,
        ask.as_ref(),
        omo_form_is_trusted(agent, session.agent_status),
        &open,
    )
}

// ---------------------------------------------------------------------------------------------
// Answer planning
// ---------------------------------------------------------------------------------------------

/// The keys that answer a prompt on the original pane (frozen contract §6).
///
/// Plans from the card [detect_reference_prompt] remembered for this id, exactly as upstream
/// plans from `parsedByPublicPrompt`. An id this module never detected is refused with
/// [ScopeErrorCode::InvalidRequest] rather than answered by a guess.
///
/// A Codex model list's row names its own key off the screen, and this entry point has no screen
/// to read, so such a card is refused with [ScopeErrorCode::Unsupported]: the answer route
/// resolves it on the screen it just read ([ReferencePromptAnswers::answer]).
pub fn reference_answer_keys(
    prompt: &ReferencePrompt,
    answer: &ReferencePromptAnswer,
) -> Result<Vec<ReferenceKeyStep>, ScopeErrorCode> {
    let card = reference_prompt_card(&prompt.id).ok_or(ScopeErrorCode::InvalidRequest)?;
    Ok(PlannedAnswerKeys::steps(plan_answer_keys(
        &card, prompt, answer, None,
    )?))
}

/// Plan the keys that answer the Codex `/model` menu currently on `screen`.
///
/// This is the same planner [ReferencePromptAnswers::answer] uses for a Codex card:
/// [plan_reference_codex_answer], then the row key the screen names. A screen that is
/// not that menu is refused. Nothing is typed here.
pub fn plan_codex_model_menu_answer(
    screen: &str,
    option_index: u32,
) -> Result<Vec<ReferenceKeyStep>, ScopeErrorCode> {
    let Some(parsed) = parse_reference_codex_prompt(screen) else {
        return Err(ScopeErrorCode::RequestConflict);
    };
    if parsed.responder != ReferenceCodexResponder::Model {
        return Err(ScopeErrorCode::RequestConflict);
    }
    let card = ReferencePromptCard::Codex(parsed);
    let prompt = card.prompt().clone();
    let answer = ReferencePromptAnswer {
        option_index: Some(option_index),
        ..ReferencePromptAnswer::default()
    };
    Ok(PlannedAnswerKeys::steps(plan_answer_keys(
        &card,
        &prompt,
        &answer,
        Some(screen),
    )?))
}

/// An answer's keys, split where the pane commits to a row.
///
/// `moves` are the leading arrow keys that walk the highlight; `commit` is the first key after
/// them, the one that acts on the row the highlight then stands on (Enter, or a list's own pick
/// key); `follow` is the rest (a typed answer and its Enter, a multiple choice's later toggles).
/// The answer route writes the moves, reads the screen until it shows `expected_selected_index`
/// on the same card, and only then writes the commit.
#[derive(Debug, Clone, PartialEq)]
struct PlannedAnswerKeys {
    moves: Vec<ReferenceKeyStep>,
    commit: ReferenceKeyStep,
    follow: Vec<ReferenceKeyStep>,
    /// The row the commit must find highlighted, when the commit acts on the highlighted row and
    /// the card's highlight is readable. `None` with non-empty `moves` is a plan whose moves
    /// cannot be verified, which the answer route refuses before any key.
    expected_selected_index: Option<usize>,
    /// The commit is the key a Codex model list's footer names for the row: the footer the screen
    /// shows after the moves must still name it.
    footer_row_key: bool,
}

impl PlannedAnswerKeys {
    /// Split a flat plan. `None` for a plan with no key (the folded widget's validation plans).
    fn split(
        steps: Vec<ReferenceKeyStep>,
        caret: Option<usize>,
        footer_row_key: bool,
    ) -> Option<Self> {
        let last = steps.len().checked_sub(1)?;
        // A plan of moves alone (a multiple choice that only leaves its tab) commits with its last.
        let at = steps
            .iter()
            .position(|step| !is_row_move(step))
            .unwrap_or(last);
        let mut steps = steps.into_iter();
        let moves: Vec<ReferenceKeyStep> = steps.by_ref().take(at).collect();
        let commit = steps.next()?;
        let follow = steps.collect();
        // A direct key (a digit, a typed prefix, `tab`) with no move before it answers its own
        // row wherever the highlight stands; anything after a move, Enter, and a list's own pick
        // key act on the highlighted row.
        let on_highlight = !moves.is_empty() || footer_row_key || commit.keys == ["enter"];
        let expected_selected_index = if on_highlight {
            caret.and_then(|row| row_after_moves(row, &moves))
        } else {
            None
        };
        Some(Self {
            moves,
            commit,
            follow,
            expected_selected_index,
            footer_row_key,
        })
    }

    /// The flat plan again, for the entry points that only name keys.
    fn steps(planned: Option<Self>) -> Vec<ReferenceKeyStep> {
        let Some(planned) = planned else {
            return Vec::new();
        };
        let mut steps = planned.moves;
        steps.push(planned.commit);
        steps.extend(planned.follow);
        steps
    }

    /// Must the screen be read again before the commit?
    fn verifies_before_commit(&self) -> bool {
        !self.moves.is_empty() || self.expected_selected_index.is_some() || self.footer_row_key
    }
}

/// Is this step one arrow key, which moves a highlight rather than acting on a row?
fn is_row_move(step: &ReferenceKeyStep) -> bool {
    step.text.is_none()
        && matches!(step.keys.as_slice(), [key] if matches!(key.as_str(), "up" | "down" | "left" | "right"))
}

/// The row the highlight reaches from `row` after `moves`, when every move is one row up or down
/// and none walks off the top. A sideways move (a button bar) names no row.
fn row_after_moves(row: usize, moves: &[ReferenceKeyStep]) -> Option<usize> {
    moves.iter().try_fold(row, |row, step| {
        match step.keys.first().map(String::as_str) {
            Some("down") => row.checked_add(1),
            Some("up") => row.checked_sub(1),
            _ => None,
        }
    })
}

/// The keys for one card, planned from the card itself.
///
/// `screen` is the screen this answer was planned against, for the plans that leave a key to it
/// (a Codex model list's row). The pure entry point passes `None` and refuses those plans.
/// `Ok(None)` is a valid answer that plans no key (the folded OmO widget validates an answer that
/// the opened form then plans).
fn plan_answer_keys(
    card: &ReferencePromptCard,
    prompt: &ReferencePrompt,
    answer: &ReferencePromptAnswer,
    screen: Option<&str>,
) -> Result<Option<PlannedAnswerKeys>, ScopeErrorCode> {
    if card.prompt() != prompt {
        // The card is not the card asked about: the caller's prompt has changed under it.
        return Err(ScopeErrorCode::RequestConflict);
    }
    let mut footer_row_key = false;
    let steps = match card {
        ReferencePromptCard::Claude(parsed) => {
            plan_claude_answer(parsed, answer).map_err(|_| ScopeErrorCode::InvalidRequest)?
        }
        ReferencePromptCard::Codex(parsed) => {
            let steps = plan_reference_codex_answer(parsed, answer)
                .map_err(|_| ScopeErrorCode::InvalidRequest)?;
            let mut planned = Vec::with_capacity(steps.len());
            for step in &steps {
                match step {
                    ReferenceCodexAnswerStep::Keys(keys) => {
                        planned.push(ReferenceKeyStep::keys(keys.clone()));
                    }
                    ReferenceCodexAnswerStep::Text(text) => {
                        planned.push(ReferenceKeyStep::typed(text.clone()));
                    }
                    // The row's own key is the screen's to name, but the screen read here is
                    // the one before the moves: its footer belongs to the row the cursor is
                    // leaving. Only the card's own `row_key` (resolved for the rows it offers)
                    // names the key of the row the moves land on, and the screen must still say
                    // the same. A list whose cursor row only opens another list has no
                    // `row_key`, and is refused rather than answered with that row's Enter,
                    // which on a level row saves the level as the default.
                    ReferenceCodexAnswerStep::Pick => {
                        let footer = screen.and_then(codex_row_key_on_screen);
                        match (&parsed.row_key, footer) {
                            (Some(row_key), Some(footer)) if *row_key == footer => {
                                planned.push(footer);
                                footer_row_key = true;
                            }
                            _ => return Err(ScopeErrorCode::Unsupported),
                        }
                    }
                }
            }
            planned
        }
        // Planned from the card in hand: the lanes' registries are keyed by a cursor-free id, so
        // another pane's (or an older) read of the same card could supply the cursor.
        ReferencePromptCard::Omo(card) => omo_answer_plan(card, answer)?,
        ReferencePromptCard::Omp(card) => card.answer_steps(answer)?,
        ReferencePromptCard::Pi(_) => {
            plan_pi_answer(prompt, answer).map_err(|_| pi_answer_error_code())?
        }
        ReferencePromptCard::Screen(card) => card.answer_steps(answer)?,
    };
    Ok(PlannedAnswerKeys::split(
        steps,
        card.selected_index(),
        footer_row_key,
    ))
}

/// The key a Codex model list's footer names, read off the screen an answer was planned against.
///
/// The pinned reader finds the last line whose own footer — that line and the two after it,
/// joined, blanks and rules dropped — names a key (`parse_codex_model`'s `hint_index`), so this
/// walks the screen the same way. Those helpers are reproduced here because the codex lane keeps
/// them private and exposes only [codex_model_row_key].
fn codex_row_key_on_screen(screen: &str) -> Option<ReferenceKeyStep> {
    let lines = screen_lines(screen);
    (0..lines.len())
        .rev()
        .find_map(|index| codex_model_row_key(&codex_footer(&lines, index)))
}

/// The bytes one planned key names on the original pane.
///
/// Upstream names keys and hands the names to herdr's own `pane.send_keys` RPC, which owns the
/// mapping; Ferryx's writer takes bytes, so the mapping lives here beside the plans that produce
/// the names. A name this table does not carry is `None`: a plan this reader cannot send is
/// refused, never approximated.
pub fn reference_key_bytes(name: &str) -> Option<&'static [u8]> {
    let bytes: &'static [u8] = match name {
        "up" => b"\x1b[A",
        "down" => b"\x1b[B",
        "right" => b"\x1b[C",
        "left" => b"\x1b[D",
        "enter" => b"\r",
        "esc" => b"\x1b",
        "space" => b" ",
        "tab" => b"\t",
        "shift+tab" => b"\x1b[Z",
        "backspace" => b"\x7f",
        "alt+up" => b"\x1b\x1b[A",
        "alt+down" => b"\x1b\x1b[B",
        "ctrl+k" => b"\x0b",
        "ctrl+u" => b"\x15",
        _ => return None,
    };
    Some(bytes)
}

/// The bytes one planned step writes: its named keys when it has any, else its text.
///
/// Upstream's executor takes `keys` first and `text` only when there are none; a step that
/// carries neither writes nothing.
pub fn reference_key_step_bytes(step: &ReferenceKeyStep) -> Result<Vec<u8>, ScopeErrorCode> {
    if !step.keys.is_empty() {
        let mut bytes = Vec::new();
        for key in &step.keys {
            bytes.extend_from_slice(reference_key_bytes(key).ok_or(ScopeErrorCode::Unsupported)?);
        }
        return Ok(bytes);
    }
    Ok(step.text.as_deref().unwrap_or_default().as_bytes().to_vec())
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
            .is_some_and(|text| text.trim().chars().any(char::is_control))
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

        // The screen as it is now: the revision the card was rendered from is checked against it.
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
        if fresh.revision != request.payload.screen_revision {
            return refused(
                ScopeErrorCode::RequestConflict,
                true,
                REFERENCE_PROMPT_STALE_SCREEN_MESSAGE,
            );
        }

        // The card is detected again on the screen as it is now: every family's registry is
        // refreshed, and the card the user answered must still be the card on the screen.
        // The pane's own agent, never the card's: a card read on another pane must pass this
        // pane's trust rule again.
        let agent = request.agent;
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
        let planned = match plan_answer_keys(
            &card,
            &prompt,
            &request.payload.answer,
            Some(screen_text.as_str()),
        ) {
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
        for bytes in follow.iter().filter(|bytes| !bytes.is_empty()) {
            clock.sleep_ms(REFERENCE_PROMPT_STEP_GAP_MS).await;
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
            &request.payload.screen_revision,
        );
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
        self.dispatched.store(true, AtomicOrdering::SeqCst);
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

// ---------------------------------------------------------------------------------------------
// The codex lane's private line helpers, for the one key it leaves to the screen
// ---------------------------------------------------------------------------------------------

/// The screen's lines, escape sequences off and a trailing CR trimmed.
fn screen_lines(screen: &str) -> Vec<String> {
    re_ansi()
        .replace_all(screen, "")
        .split('\n')
        .map(|line| line.strip_suffix('\r').unwrap_or(line).to_string())
        .collect()
}

fn re_ansi() -> &'static Regex {
    static CELL: OnceLock<Regex> = OnceLock::new();
    CELL.get_or_init(|| {
        Regex::new(r"\x1b\[[0-?]*[ -/]*[@-~]").expect("the pinned ansi pattern is valid")
    })
}

fn re_divider() -> &'static Regex {
    static CELL: OnceLock<Regex> = OnceLock::new();
    CELL.get_or_init(|| {
        Regex::new(r"^[\s╭╮╰╯├┤┬┴┼─━═╌▔]+$").expect("the pinned divider pattern is valid")
    })
}

/// A line without its escape sequences, its box drawing and its surrounding space.
fn clean_screen_line(raw: &str) -> String {
    let mut line = re_ansi().replace_all(raw, "").to_string();
    line = line.trim().to_string();
    if let Some(rest) = line.strip_prefix('│') {
        line = rest.trim_start().to_string();
    }
    if let Some(rest) = line.strip_suffix('│') {
        line = rest.trim_end().to_string();
    }
    line.trim().to_string()
}

fn is_screen_divider(line: &str) -> bool {
    let value = clean_screen_line(line);
    !value.is_empty() && re_divider().is_match(&value)
}

/// A line and the two after it as one, blanks and rules dropped: the codex lane's `wrapped`.
fn codex_footer(lines: &[String], index: usize) -> String {
    let end = (index + CODEX_FOOTER_SPAN).min(lines.len());
    if index >= end {
        return String::new();
    }
    lines[index..end]
        .iter()
        .map(|line| clean_screen_line(line))
        .filter(|line| !line.is_empty() && !is_screen_divider(line))
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
    use std::sync::Arc;

    use tokio::sync::oneshot;
    use tokio::sync::Mutex as AsyncMutex;

    use super::super::input::ReferenceSubmitRequest;
    use super::super::types::{ReferenceSubmitOrigin, ReferenceSubmitPayload};
    use crate::scoped_contracts::{Epoch, TargetRef};

    // -----------------------------------------------------------------------------------------
    // Fixtures, each one already proven to parse by its own family's tests
    // -----------------------------------------------------------------------------------------

    const CLAUDE_QUESTION: &str = include_str!("fixtures/claude/prompt/question.screen");
    const CODEX_MENU: &str = include_str!("fixtures/codex/menu.txt");
    const CODEX_MODEL_LIST: &str = include_str!("fixtures/codex/model-list.txt");
    const CODEX_MODEL_LEVELS_MORE: &str = include_str!("fixtures/codex/model-levels-more-row.txt");
    const OMP_QUESTION_MOVED: &str = include_str!("fixtures/omp-prompt/question-single-moved.txt");
    const OMP_QUESTION: &str = include_str!("fixtures/omp-prompt/question-single.txt");
    const PI_DIALOG: &str = include_str!("fixtures/prompt-pi/dialog-select.txt");
    const OMO_FORM: &str = include_str!("fixtures/prompt-omo/form-tabbed.screen");
    const OMO_WIDGET: &str = include_str!("fixtures/prompt-omo/widget-pending.screen");
    const OMO_FORM_OPENED: &str = include_str!("fixtures/prompt-omo/form-widget-opened.screen");
    const OMO_ASKS_TWO: &str = include_str!("fixtures/prompt-omo/asks-two-questions.jsonl");
    const OMO_ASKS_FOLDED: &str = include_str!("fixtures/prompt-omo/asks-folded.jsonl");
    const OMO_SHELL_QUOTED: &str = include_str!("fixtures/prompt-omo/form-shell-quoted.screen");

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
        for agent in ["prime-agent", "droid", "antigravity", "agy"] {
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
    const SCREEN_FAMILY_CAPTURES: [(&str, &str); 11] = [
        (
            "opencode",
            include_str!("fixtures/opencode/prompt/approval.screen"),
        ),
        (
            "copilot",
            include_str!("fixtures/copilot/prompt/approval.screen"),
        ),
        (
            "cline",
            include_str!("fixtures/cline/prompt/approval.screen"),
        ),
        (
            "crush",
            include_str!("fixtures/crush/prompt/approval.screen"),
        ),
        ("grok", include_str!("fixtures/grok/prompt/approval.screen")),
        (
            "aider",
            include_str!("fixtures/aider/prompt/approval-run-shell.screen"),
        ),
        (
            "gjc",
            include_str!("fixtures/gjc/prompt/approval-ask.screen"),
        ),
        ("omp", include_str!("fixtures/omp/prompt/approval.screen")),
        (
            "omp",
            include_str!("fixtures/omp/prompt/question-single.screen"),
        ),
        (
            "omp",
            include_str!("fixtures/omp/prompt/question-multi.screen"),
        ),
        (
            "cursor",
            include_str!("fixtures/cursor/prompt/approval.screen"),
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
            "claude", "codex", "omo", "omp", "pi", "opencode", "copilot", "cline", "crush", "grok",
            "aider", "kimi", "gjc", "cursor",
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
            "opencode", "copilot", "cline", "crush", "grok", "aider", "kimi", "gjc", "cursor",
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
        };
        let trusted = ReferencePromptSession {
            session_jsonl: None,
            agent_status: Some("blocked"),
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
        let levels = include_str!("fixtures/codex/model-levels.txt");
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
        // the key that opens a folded form is carried, and it is not the bare Up
        assert_eq!(
            reference_key_bytes(REFERENCE_OMO_OPEN_FORM_KEY),
            Some(b"\x1b\x1b[A".as_slice())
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
    fn awaiting(ledger: &Mutex<ReferenceOccurrenceLedger>, session: &str) -> Option<String> {
        ledger
            .lock()
            .unwrap()
            .panes
            .get(session)
            .and_then(|pane| pane.showing.clone())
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
    async fn a_screen_that_moved_since_the_card_was_rendered_is_refused_with_nothing_sent() {
        let prompt = detect_reference_prompt("claude", CLAUDE_QUESTION).expect("a claude card");
        let target = target("sess-1");
        let writer = RecordingWriter::new();
        let clock = ManualClock::default();
        let step = SharedStep::default();
        let mut moved = snapshot(CLAUDE_QUESTION);
        moved.revision = "rev-2".to_string();
        let reader = ScriptedScreen::many(vec![Ok(moved)]);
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
        assert!(writer.log().is_empty(), "a stale card types nothing");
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
            Some("\u{1b}\u{1b}[A"),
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
            vec!["\u{1b}\u{1b}[A".to_string()],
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
            vec!["\u{1b}\u{1b}[A".to_string()],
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

    // -----------------------------------------------------------------------------------------
    // Restart: the durable occurrence, and a process that has never seen it
    // -----------------------------------------------------------------------------------------

    use crate::agent_control::pending_input::{
        open as open_pending_input, NewPendingInput, PendingInputOption,
    };
    use crate::daemon::server::DaemonServer;
    use crate::terminal::TerminalService;
    use crate::worktree::registry::WorkspaceRegistry;

    const RESTART_SESSION: &str = "sess-restart-reask";
    const RESTART_PROCESS_SESSION: &str = "sess-restart-process-cache";
    const RESTART_REVISION: &str = "rev-restart-1";
    const RESTART_NOW: u64 = 1_700_000_000;

    /// A private disk journal written by one daemon and reopened by a second one, so the rows come
    /// back from the file and not from the store that wrote them.
    async fn restart_services(
        root: &std::path::Path,
        sessions: Vec<NewPendingInput>,
    ) -> Arc<crate::daemon::MachineServices> {
        let root = root.to_path_buf();
        crate::ipc::run_blocking(move || {
            let config = root.join("config");
            let auth = root.join("auth");
            let first = DaemonServer::new_with_paths(Some(config.clone()), Some(auth.clone()));
            let written = first
                .remote_state()
                .machine_services
                .clone()
                .expect("the daemon owns a machine journal");
            for request in sessions {
                open_pending_input(&written.workspaces.journal, request, RESTART_NOW)
                    .expect("the later occurrence is journaled");
            }
            drop(written);
            drop(first);
            let restarted = DaemonServer::new_with_paths(Some(config), Some(auth));
            Ok::<_, crate::ipc::error::IpcError>(
                restarted
                    .remote_state()
                    .machine_services
                    .clone()
                    .expect("the restarted daemon reopens the same journal"),
            )
        })
        .await
        .expect("daemon journal")
    }

    fn restart_gateway(
        services: Option<Arc<crate::daemon::MachineServices>>,
    ) -> Arc<RemoteGatewayState> {
        let mut gateway = RemoteGatewayState::new(
            Arc::new(TerminalService::default()),
            WorkspaceRegistry::new(),
        );
        if let Some(services) = services {
            gateway.machine_services = Some(services);
        }
        Arc::new(gateway)
    }

    fn later_occurrence(session: &str, revision: &str, prompt_id: String) -> NewPendingInput {
        NewPendingInput {
            prompt_id,
            session_id: session.to_string(),
            screen_revision: revision.to_string(),
            question: "Which package manager should I use?".into(),
            options: vec![PendingInputOption {
                key: "0".into(),
                label: "npm".into(),
            }],
            kind: "choice".into(),
            needs_confirmation: false,
        }
    }

    fn fresh_ledger() -> Mutex<ReferenceOccurrenceLedger> {
        Mutex::new(ReferenceOccurrenceLedger::default())
    }

    fn open_ids_read_back_from_disk(path: &std::path::Path) -> Vec<String> {
        let mut ids: Vec<String> =
            crate::remote::machine_operation_journal::MachineOperationJournal::open(
                path.to_path_buf(),
            )
            .open_pending_inputs()
            .expect("the journal reads")
            .into_iter()
            .map(|input| input.prompt_id)
            .collect();
        ids.sort();
        ids
    }

    fn full_read() -> Option<ReferencePrompt> {
        detect_reference_prompt_in_session(
            "claude",
            CLAUDE_QUESTION,
            &ReferencePromptSession::default(),
        )
    }

    /// The card's content id, the later asking's public id, and the journaled row that names it.
    fn restart_case() -> (String, String, NewPendingInput) {
        let content = full_read().expect("a claude card").id;
        let later = format!("{content}{REFERENCE_PROMPT_OCCURRENCE_SEPARATOR}1");
        (
            content.clone(),
            later.clone(),
            later_occurrence(RESTART_SESSION, RESTART_REVISION, later),
        )
    }

    #[tokio::test]
    async fn a_restarted_daemon_restores_the_journaled_later_occurrence_on_a_full_read() {
        let (content, later, _) = restart_case();
        let row = later_occurrence(RESTART_PROCESS_SESSION, RESTART_REVISION, later.clone());
        let root = tempfile::tempdir().expect("tempdir");
        let services = restart_services(root.path(), vec![row]).await;
        let journal = &services.workspaces.journal;
        let stored = crate::agent_control::pending_input::get_for_session(
            journal,
            &later,
            RESTART_PROCESS_SESSION,
        )
        .expect("the journal reopens");
        let stored = match stored {
            crate::agent_control::pending_input::PendingInputEntry::Owned(stored) => *stored,
            other => panic!("this pane owns the row it wrote, got {other:?}"),
        };
        assert_eq!(
            stored.prompt_id, later,
            "the later occurrence is on disk under its own id"
        );
        assert_eq!(stored.screen_revision, RESTART_REVISION);
        assert!(stored.is_open());
        let state = restart_gateway(Some(services));

        let prompt = reference_prompt_occurrence_after_restart(
            &state,
            RESTART_PROCESS_SESSION,
            full_read(),
            RESTART_REVISION,
        )
        .await
        .expect("the journal reopens")
        .expect("the pane still shows the card");

        assert_eq!(
            prompt.id, later,
            "the persisted asking is the one on screen"
        );
        assert_eq!(
            reference_prompt_current_id(RESTART_PROCESS_SESSION, &content),
            prompt.id,
            "the pre-write occurrence check agrees with the id the read returned"
        );
        assert_ne!(
            reference_prompt_current_id(RESTART_PROCESS_SESSION, &content),
            content,
            "the earlier asking's id is not what stands between a stale answer and this one"
        );
    }

    #[tokio::test]
    async fn a_full_read_that_matches_no_trusted_row_keeps_the_first_asking() {
        let (content, later, row) = restart_case();
        for (label, rows, session, revision) in [
            (
                "another pane",
                vec![later_occurrence(
                    "sess-other-pane",
                    RESTART_REVISION,
                    later.clone(),
                )],
                RESTART_SESSION,
                RESTART_REVISION,
            ),
            (
                "another screen",
                vec![later_occurrence(
                    RESTART_SESSION,
                    "rev-other-screen",
                    later.clone(),
                )],
                RESTART_SESSION,
                RESTART_REVISION,
            ),
            (
                "the earlier asking",
                vec![later_occurrence(
                    RESTART_SESSION,
                    RESTART_REVISION,
                    content.clone(),
                )],
                RESTART_SESSION,
                RESTART_REVISION,
            ),
            (
                "another screen than the read",
                vec![row.clone()],
                RESTART_SESSION,
                "rev-restart-2",
            ),
        ] {
            let root = tempfile::tempdir().expect("tempdir");
            let services = restart_services(root.path(), rows).await;
            let state = restart_gateway(Some(services));
            let ledger = fresh_ledger();

            let prompt = reference_prompt_occurrence_after_restart_in(
                &ledger,
                &state,
                session,
                full_read(),
                revision,
            )
            .await
            .expect("the journal is readable")
            .expect("the pane still shows the card");

            assert_eq!(
                prompt.id, content,
                "{label} is not evidence about this asking"
            );
            assert_eq!(
                reference_prompt_current_id_in(&ledger, session, &content),
                prompt.id,
                "{label}: the pre-write check agrees"
            );
        }
    }

    #[tokio::test]
    async fn two_open_askings_refuse_the_read_and_leave_both_rows_alone() {
        let (content, later, row) = restart_case();
        let second = format!("{content}{REFERENCE_PROMPT_OCCURRENCE_SEPARATOR}2");
        let cases = [
            (
                "the first asking beside the later one",
                vec![
                    later_occurrence(RESTART_SESSION, RESTART_REVISION, content.clone()),
                    row.clone(),
                ],
                [content.clone(), later.clone()],
            ),
            (
                "two later askings",
                vec![
                    row.clone(),
                    later_occurrence(RESTART_SESSION, RESTART_REVISION, second.clone()),
                ],
                [later.clone(), second.clone()],
            ),
        ];
        for (label, rows, expected) in cases {
            let root = tempfile::tempdir().expect("tempdir");
            let services = restart_services(root.path(), rows).await;
            let journal_path = root.path().join("machine-operations.v1.json");
            let before = open_ids_read_back_from_disk(&journal_path);
            assert_eq!(
                before.len(),
                2,
                "{label}: precondition, two askings are open"
            );
            assert!(
                expected.iter().all(|id| before.contains(id)),
                "{label}: {before:?}"
            );
            let state = restart_gateway(Some(Arc::clone(&services)));
            let ledger = fresh_ledger();

            let refused = reference_prompt_occurrence_after_restart_in(
                &ledger,
                &state,
                RESTART_SESSION,
                full_read(),
                RESTART_REVISION,
            )
            .await;

            let error = refused.expect_err("two open askings are not one asking on screen");
            assert_eq!(
                error.code,
                ScopeErrorCode::RequestConflict,
                "{label}: {error:?}"
            );
            assert_eq!(
                reference_prompt_current_id_in(&ledger, RESTART_SESSION, &content),
                content,
                "{label}: a refused read exposes no asking, not even the first one"
            );
            assert_eq!(
                open_ids_read_back_from_disk(&journal_path),
                before,
                "{label}: a refused read writes nothing durably, so no third asking is minted"
            );
        }
    }

    #[tokio::test]
    async fn an_unreadable_journal_is_refused_instead_of_becoming_a_new_asking() {
        let (content, later, _) = restart_case();
        let root = tempfile::tempdir().expect("tempdir");
        std::fs::write(
            root.path().join("machine-operations.v1.json"),
            b"{not a store",
        )
        .expect("the journal path is writable");
        let services = restart_services(root.path(), vec![]).await;
        let state = restart_gateway(Some(services));
        let ledger = fresh_ledger();

        let refused = reference_prompt_occurrence_after_restart_in(
            &ledger,
            &state,
            RESTART_SESSION,
            full_read(),
            RESTART_REVISION,
        )
        .await;

        let error = refused.expect_err("an unreadable journal cannot restore an asking");
        assert_eq!(error.code, ScopeErrorCode::InventoryIncomplete, "{error:?}");
        assert_eq!(
            reference_prompt_current_id_in(&ledger, RESTART_SESSION, &content),
            content,
            "{later} is not claimed out of a journal that could not be read"
        );
    }

    #[tokio::test]
    async fn an_in_process_occurrence_is_never_pushed_back_by_the_journal() {
        let (content, later, row) = restart_case();
        let root = tempfile::tempdir().expect("tempdir");
        let services = restart_services(root.path(), vec![row]).await;
        let state = restart_gateway(Some(services));
        let ledger = fresh_ledger();

        for revision in ["rev-answer-1", "rev-answer-2"] {
            let seen =
                reference_prompt_occurrence_in(&ledger, RESTART_SESSION, full_read(), revision)
                    .expect("listed");
            mark_reference_prompt_answered_in(&ledger, RESTART_SESSION, &seen.id, revision);
            assert!(
                reference_prompt_occurrence_in(&ledger, RESTART_SESSION, None, "rev-working")
                    .is_none(),
                "the card left the pane after it was answered on {revision}"
            );
        }
        let ahead = format!("{content}{REFERENCE_PROMPT_OCCURRENCE_SEPARATOR}2");
        assert_eq!(
            reference_prompt_occurrence_in(&ledger, RESTART_SESSION, full_read(), RESTART_REVISION)
                .expect("listed again")
                .id,
            ahead,
            "precondition: this process is ahead of the journaled {later}"
        );

        let prompt = reference_prompt_occurrence_after_restart_in(
            &ledger,
            &state,
            RESTART_SESSION,
            full_read(),
            RESTART_REVISION,
        )
        .await
        .expect("the journal is readable")
        .expect("still shown");

        assert_eq!(
            prompt.id, ahead,
            "the journal is behind this process: {later}"
        );
        assert_eq!(
            reference_prompt_current_id_in(&ledger, RESTART_SESSION, &content),
            ahead
        );
    }

    #[tokio::test]
    async fn a_gateway_with_no_journal_and_a_missing_card_keep_the_plain_occurrence() {
        let (content, _, _) = restart_case();
        let bare = restart_gateway(None);
        let ledger = fresh_ledger();
        assert_eq!(
            reference_prompt_occurrence_after_restart_in(
                &ledger,
                &bare,
                RESTART_SESSION,
                full_read(),
                RESTART_REVISION,
            )
            .await
            .expect("a gateway with no journal is not an error")
            .map(|prompt| prompt.id),
            Some(content.clone()),
            "a caller with no journal keeps the previous behaviour"
        );

        let root = tempfile::tempdir().expect("tempdir");
        let (_, later, row) = restart_case();
        let services = restart_services(root.path(), vec![row]).await;
        let state = restart_gateway(Some(services));
        let ledger = fresh_ledger();
        assert!(reference_prompt_occurrence_after_restart_in(
            &ledger,
            &state,
            RESTART_SESSION,
            None,
            RESTART_REVISION,
        )
        .await
        .expect("a screen with no card is not an error")
        .is_none());
        assert_eq!(
            reference_prompt_current_id_in(&ledger, RESTART_SESSION, &content),
            content,
            "a read that found no card seeds nothing, so {later} stays unclaimed"
        );
    }
}
