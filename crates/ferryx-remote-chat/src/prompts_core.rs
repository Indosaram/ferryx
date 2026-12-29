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
//! `alt+up`/`alt+down` are xterm's modified arrows, which OmO reads as one key, and
//! `ctrl+k`/`ctrl+u` the control bytes.

use std::collections::{HashMap, VecDeque};
use std::sync::{Mutex, OnceLock};

use regex::Regex;
use sha2::{Digest, Sha256};

use ferryx_foundation::scoped_contracts::ScopeErrorCode;

use super::prompt_claude::{parse_claude_prompt, plan_claude_answer, ClaudePrompt};
use super::prompt_codex::{
    codex_model_row_key, parse_reference_codex_prompt, plan_reference_codex_answer,
    ReferenceCodexAnswerStep, ReferenceCodexPrompt, ReferenceCodexResponder,
};
use super::prompt_omo::{
    omo_answer_plan, omo_approval_card, omo_card_for_screen, omo_dialog_on_screen,
    omo_form_is_trusted, omo_form_on_screen, omo_reads_forms, omo_runtime_agent,
    omo_verified_agent, open_omo_asks, pending_omo_ask, OmoCard, OmoResponder,
};
use super::prompt_omp::{detect_omp_prompt_card, remember_omp_prompt, OmpPromptCard};
use super::prompt_pi::{
    parse_pi_prompt, pi_answer_error_code, pi_prompt_cursor, plan_pi_answer, PI_AGENT,
};
use super::types::{
    PendingPermission, ReferenceKeyStep, ReferencePrompt, ReferencePromptAnswer,
    ReferencePromptDetector, ReferencePromptKind, ReferencePromptOption,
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
pub const CODEX_FOOTER_SPAN: usize = 3;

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
    Antigravity,
}

impl ReferencePromptFamily {
    /// Every family, in the order the reference's `parsePrompt` reaches the arms.
    pub const ALL: [Self; 15] = [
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
        Self::Antigravity,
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
            Self::Antigravity => super::prompt_antigravity::REFERENCE_ANTIGRAVITY_AGENT,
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
            Self::Antigravity => super::prompt_antigravity::detect_reference_antigravity_prompt,
        }
    }

    /// The screen reader of a family answered through a [ScreenPromptCard], if it is one.
    pub fn screen_reader(self) -> Option<fn(&str) -> Option<ScreenPromptCard>> {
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
            Self::Antigravity => super::prompt_antigravity::parse_antigravity_prompt,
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
            Self::Antigravity => super::prompt_antigravity::antigravity_reads_agent(agent),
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
const _: [ReferencePromptDetector; 15] = [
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
    super::prompt_antigravity::detect_reference_antigravity_prompt,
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
    /// Checked state per option for multi-select cards.
    pub checked: Vec<bool>,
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
            checked: Vec::new(),
        }
    }

    /// The keys that answer this card: one option, or a typed answer where the prompt takes one.
    pub fn answer_steps(
        &self,
        answer: &ReferencePromptAnswer,
    ) -> Result<Vec<ReferenceKeyStep>, ScopeErrorCode> {
        if self.family == ReferencePromptFamily::Antigravity && self.prompt.multi_select {
            if let Some(text) = answer.custom_text.as_deref() {
                if answer.option_index.is_some() || answer.option_indices.is_some() {
                    return Err(ScopeErrorCode::InvalidRequest);
                }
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
            let indices = answer
                .option_indices
                .as_ref()
                .ok_or(ScopeErrorCode::InvalidRequest)?;
            if answer.option_index.is_some() {
                return Err(ScopeErrorCode::InvalidRequest);
            }
            let mut want = vec![false; self.prompt.options.len()];
            for &idx in indices {
                let i = idx as usize;
                if i >= want.len() {
                    return Err(ScopeErrorCode::InvalidRequest);
                }
                if self.option_keys.get(i).and_then(|k| k.as_ref()).is_none() {
                    return Err(ScopeErrorCode::Unsupported);
                }
                want[i] = true;
            }
            let mut steps = Vec::new();
            for (i, &w) in want.iter().enumerate() {
                let is_checked = self.checked.get(i).copied().unwrap_or(false);
                if is_checked != w {
                    if let Some(Some(keys)) = self.option_keys.get(i) {
                        steps.extend(keys.iter().cloned());
                    }
                }
            }
            steps.push(ReferenceKeyStep::keys(["enter"]));
            return Ok(steps);
        }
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
pub fn screen_row_moves(from: usize, to: usize) -> Vec<ReferenceKeyStep> {
    let key = if to > from { "down" } else { "up" };
    (0..from.abs_diff(to))
        .map(|_| ReferenceKeyStep::keys([key]))
        .collect()
}

/// Every line of the screen with its escape sequences off, nothing else changed.
pub fn raw_screen_lines(screen: &str) -> Vec<String> {
    screen_lines(screen)
}

/// A line without its escape sequences and without every box side bar (`│`, `┃`) and space at
/// either end, so a row of a box nested in another box reads as its own text.
pub fn strip_box_bars(raw: &str) -> String {
    re_ansi()
        .replace_all(raw, "")
        .trim_matches(|c: char| c == '│' || c == '┃' || c.is_whitespace())
        .to_string()
}

/// The screen's lines with every box side bar off, blanks and rules dropped.
pub fn bare_screen_lines(screen: &str) -> Vec<String> {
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
    /// The permission requests the agent holds open (its state extension's report).
    pub permissions: &'a [PendingPermission],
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
pub const REFERENCE_PROMPT_OCCURRENCE_SESSIONS: usize = 256;
/// How many distinct cards one pane remembers before the ones it is not showing are dropped.
pub const REFERENCE_PROMPT_OCCURRENCE_CARDS: usize = 64;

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
pub struct ReferencePaneOccurrences {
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
    pub fn found(&mut self) {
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
pub struct ReferenceOccurrenceLedger {
    order: VecDeque<String>,
    panes: HashMap<String, ReferencePaneOccurrences>,
}

impl ReferenceOccurrenceLedger {
    /// The card the ledger still counts as waiting on `session`.
    pub fn showing(&self, session: &str) -> Option<&str> {
        self.panes.get(session)?.showing.as_deref()
    }

    pub fn pane(&mut self, session: &str) -> &mut ReferencePaneOccurrences {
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

pub fn reference_occurrence_ledger() -> &'static Mutex<ReferenceOccurrenceLedger> {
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

pub fn reference_prompt_occurrence_number(prompt_id: &str) -> u64 {
    prompt_id
        .rsplit_once(REFERENCE_PROMPT_OCCURRENCE_SEPARATOR)
        .and_then(|(_, number)| number.parse::<u64>().ok())
        .unwrap_or(0)
}

pub fn reference_prompt_public_id(content: &str, number: u64) -> String {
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

pub fn note_reference_prompt_occurrence_in(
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

pub fn reference_prompt_occurrence_in(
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

pub fn reference_prompt_current_id_in(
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
pub fn mark_reference_prompt_answered(session: &str, prompt_id: &str, screen_revision: &str) {
    mark_reference_prompt_answered_in(
        reference_occurrence_ledger(),
        session,
        prompt_id,
        screen_revision,
    );
}

pub fn mark_reference_prompt_answered_in(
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
pub fn settle_reference_prompt_occurrence(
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

pub fn detect_card(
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
        _ if omo_runtime_agent(agent) => {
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
pub fn omo_card(
    agent: &str,
    screen: &str,
    session: &ReferencePromptSession<'_>,
) -> Option<OmoCard> {
    // An unnamed pane reads OmO's question forms as on origin/main, with the call on screen as
    // the evidence; only an approval card needs a verified agent (below).
    if !omo_reads_forms(agent) {
        return None;
    }
    if omo_verified_agent(agent) {
        if let Some(card) = omo_approval_card(screen, session.permissions) {
            return Some(card);
        }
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

/// A prompt waiting on a pane.
#[derive(Debug, Clone, PartialEq)]
pub enum ReferenceOpenPrompt {
    /// A prompt that can be answered through its card.
    Card(Box<ReferencePrompt>),
    /// A dialog is on screen that no card can be read from, so only the terminal can answer it.
    /// The prompt says so, has no options and no typed answer, and is what reads and events show.
    Unreadable(Box<ReferencePrompt>),
}

impl ReferenceOpenPrompt {
    pub fn into_prompt(self) -> ReferencePrompt {
        match self {
            Self::Card(prompt) | Self::Unreadable(prompt) => *prompt,
        }
    }
}

/// The `answerStatus` of a prompt only the terminal can answer.
pub const REFERENCE_PROMPT_TERMINAL_ONLY: &str = "terminalOnly";

fn terminal_only_prompt(agent: &str, screen: &str) -> ReferencePrompt {
    let digest = Sha256::digest(screen.as_bytes());
    let id: String = digest
        .iter()
        .take(6)
        .map(|byte| format!("{byte:02x}"))
        .collect();
    let text = "Answer this dialog in the terminal".to_string();
    ReferencePrompt {
        id: format!("terminal-{id}"),
        agent: agent.to_string(),
        kind: ReferencePromptKind::Approval,
        title: text.clone(),
        question: text,
        body: None,
        options: Vec::new(),
        multi_select: false,
        custom_option_index: None,
        queued: None,
        steps: Vec::new(),
        fallback: Some(true),
        answer_status: Some(REFERENCE_PROMPT_TERMINAL_ONLY.to_string()),
    }
}

/// Is a prompt open on this pane? The typing gate's one question.
///
/// Read from the screen (and the session where the caller has it), never from the agent's
/// working or idle report: a permission menu can be open while the agent reports either. Text
/// typed while this is `Some` would answer or dismiss the dialog.
pub fn reference_open_prompt(
    agent: &str,
    screen: &str,
    session: &ReferencePromptSession<'_>,
) -> Option<ReferenceOpenPrompt> {
    if let Some(prompt) = detect_reference_prompt_in_session(agent, screen, session) {
        return Some(ReferenceOpenPrompt::Card(Box::new(prompt)));
    }
    (omo_runtime_agent(agent) && omo_dialog_on_screen(screen)).then(|| {
        let revision = crate::screen::reference_screen_revision(0, 0, screen);
        ReferenceOpenPrompt::Unreadable(Box::new(terminal_only_prompt(agent, &revision)))
    })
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
pub struct PlannedAnswerKeys {
    pub moves: Vec<ReferenceKeyStep>,
    pub commit: ReferenceKeyStep,
    pub follow: Vec<ReferenceKeyStep>,
    /// The row the commit must find highlighted, when the commit acts on the highlighted row and
    /// the card's highlight is readable. `None` with non-empty `moves` is a plan whose moves
    /// cannot be verified, which the answer route refuses before any key.
    pub expected_selected_index: Option<usize>,
    /// The commit is the key a Codex model list's footer names for the row: the footer the screen
    /// shows after the moves must still name it.
    pub footer_row_key: bool,
}

impl PlannedAnswerKeys {
    /// Split a flat plan. `None` for a plan with no key (the folded widget's validation plans).
    pub fn split(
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
    pub fn steps(planned: Option<Self>) -> Vec<ReferenceKeyStep> {
        let Some(planned) = planned else {
            return Vec::new();
        };
        let mut steps = planned.moves;
        steps.push(planned.commit);
        steps.extend(planned.follow);
        steps
    }

    /// Must the screen be read again before the commit?
    pub fn verifies_before_commit(&self) -> bool {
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
pub fn plan_answer_keys(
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
pub fn codex_row_key_on_screen(screen: &str) -> Option<ReferenceKeyStep> {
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
        // One sequence, not ESC and an arrow: OmO reads that pair as two keys, and the arrow then
        // recalls the last message into its input box instead of opening the form.
        "alt+up" => b"\x1b[1;3A",
        "alt+down" => b"\x1b[1;3B",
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
// The codex lane's private line helpers, for the one key it leaves to the screen
// ---------------------------------------------------------------------------------------------

/// The screen's lines, escape sequences off and a trailing CR trimmed.
pub fn screen_lines(screen: &str) -> Vec<String> {
    re_ansi()
        .replace_all(screen, "")
        .split('\n')
        .map(|line| line.strip_suffix('\r').unwrap_or(line).to_string())
        .collect()
}

pub fn re_ansi() -> &'static Regex {
    static CELL: OnceLock<Regex> = OnceLock::new();
    CELL.get_or_init(|| {
        Regex::new(r"\x1b\[[0-?]*[ -/]*[@-~]").expect("the pinned ansi pattern is valid")
    })
}

pub fn re_divider() -> &'static Regex {
    static CELL: OnceLock<Regex> = OnceLock::new();
    CELL.get_or_init(|| {
        Regex::new(r"^[\s╭╮╰╯├┤┬┴┼─━═╌▔]+$").expect("the pinned divider pattern is valid")
    })
}

/// A line without its escape sequences, its box drawing and its surrounding space.
pub fn clean_screen_line(raw: &str) -> String {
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

pub fn is_screen_divider(line: &str) -> bool {
    let value = clean_screen_line(line);
    !value.is_empty() && re_divider().is_match(&value)
}

/// A line and the two after it as one, blanks and rules dropped: the codex lane's `wrapped`.
pub fn codex_footer(lines: &[String], index: usize) -> String {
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
