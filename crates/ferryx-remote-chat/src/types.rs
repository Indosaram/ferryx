//! Frozen Herdr reference-chat contract types (task 1).
//!
//! Ported from `devswha/herdr-web-ui` @ `54e5a1f67090cb09552d182e7e30dd0ecc314918`
//! (MIT, see `docs/chat/HERDR_LICENSE`). The upstream sources that define these shapes
//! are `shared/protocol.ts` (`ConversationTurn`, `ConversationPart`,
//! `ConversationMetadata`, `InteractivePrompt`, `PromptAnswer`), `server/conversation.ts`
//! (`RecognizedConversation`, `ConversationPage`, cursor/`history_id` semantics) and
//! `src/lib/compose.ts` (submit byte shaping).
//!
//! This module is **types only**: it declares the shared wire shapes, the identity and
//! receipt helpers every lane consumes, and the public signatures the provider family
//! lanes implement. It opens no socket, spawns no process and reads no file.
//!
//! Frozen contract: `docs/chat/herdr-port-contract.md`. Do not add, rename or re-shape a
//! wire field without a new revision of that file.
//!
//! Revision 3 is additive (§10 of that contract). Absent rev3 fields are omitted so a rev2
//! page stays byte-identical. This module still opens no socket and reads no file.
//!
//! Identity, error, result and delivery-receipt types are **reused** from
//! [`crate::scoped_contracts`], never duplicated here.

use serde::{Deserialize, Serialize};

use ferryx_foundation::scoped_contracts::{
    AttachmentMediaType, AttachmentReceipt, DeliveryStage, TargetRef,
};

/// Route prefix for the reference-chat surface. Task 13 registers the routes.
pub const REFERENCE_CHAT_ROUTE_PREFIX: &str = "/api/v1/reference-chat";

/// The reference's own copy for a pane whose turns are same-pane output rather than a
/// native transcript (`ChatView.tsx` details summary). Kept byte-exact on purpose: it is
/// the disclosure the user reads, and it must not be re-worded into a promise.
pub const REFERENCE_SCROLLBACK_DISCLOSURE: &str = "Conversation unavailable — show terminal output";

/// The reference's composer cap (`compose.ts`: `MAX_COMPOSER_CHARS`), still subject to the
/// existing transport byte limit.
pub const REFERENCE_SUBMIT_MAX_CHARS: usize = 20_000;

/// How many provider-native history families the reference recognises. Fourteen readers plus
/// `Unavailable`; the 24-row action matrix lives in the contract document, not here.
pub const REFERENCE_NATIVE_HISTORY_KINDS: usize = 14;

/// A reference-chat target: the owning host + backend session + daemon incarnation, plus
/// the provider/native session identity **only where the reader identified one**.
///
/// Flattened so the wire object is the scoped `TargetRef` with one optional extra field:
/// `{ hostId, ownerId, epoch, backendSessionId, providerSessionId? }`.
///
/// A visual leaf id is never a target. `providerSessionId: None` means *unknown* — it is
/// never permission to read another session's file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReferenceTargetRef {
    #[serde(flatten)]
    pub target: TargetRef,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_session_id: Option<String>,
}

impl ReferenceTargetRef {
    /// A target whose provider session identity is not known.
    pub fn without_provider_session(target: TargetRef) -> Self {
        Self {
            target,
            provider_session_id: None,
        }
    }

    /// A target bound to a reader-identified provider session.
    pub fn with_provider_session(
        target: TargetRef,
        provider_session_id: impl Into<String>,
    ) -> Self {
        Self {
            target,
            provider_session_id: Some(provider_session_id.into()),
        }
    }

    /// Does this target carry a reader-identified provider session?
    ///
    /// Callers use this to decide whether `providerRead` may ever be claimed: with no
    /// provider session identity there is nothing to match a native observation against.
    pub fn has_provider_session(&self) -> bool {
        self.provider_session_id
            .as_deref()
            .is_some_and(|id| !id.trim().is_empty())
    }
}

/// Where a conversation page's turns came from.
///
/// Kebab-case on the wire, matching the upstream reader names.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ReferenceHistorySource {
    ClaudeTranscript,
    CodexTranscript,
    OmpTranscript,
    OmoTranscript,
    GjcTranscript,
    PiTranscript,
    CopilotTranscript,
    AntigravityTranscript,
    KimiTranscript,
    GrokTranscript,
    ClineTranscript,
    OpencodeTranscript,
    CursorTranscript,
    CrushTranscript,
    /// Same-pane output for a pane no native reader knows. A legitimate primary result,
    /// not a failure — and it must be disclosed as such.
    Scrollback,
}

impl ReferenceHistorySource {
    /// The native reader this source belongs to, or `Unavailable` for scrollback.
    pub fn native_kind(self) -> ReferenceNativeHistoryKind {
        match self {
            Self::ClaudeTranscript => ReferenceNativeHistoryKind::Claude,
            Self::CodexTranscript => ReferenceNativeHistoryKind::Codex,
            Self::OmpTranscript => ReferenceNativeHistoryKind::Omp,
            Self::OmoTranscript => ReferenceNativeHistoryKind::Omo,
            Self::GjcTranscript => ReferenceNativeHistoryKind::Gjc,
            Self::PiTranscript => ReferenceNativeHistoryKind::Pi,
            Self::CopilotTranscript => ReferenceNativeHistoryKind::Copilot,
            Self::AntigravityTranscript => ReferenceNativeHistoryKind::Antigravity,
            Self::KimiTranscript => ReferenceNativeHistoryKind::Kimi,
            Self::GrokTranscript => ReferenceNativeHistoryKind::Grok,
            Self::ClineTranscript => ReferenceNativeHistoryKind::Cline,
            Self::OpencodeTranscript => ReferenceNativeHistoryKind::Opencode,
            Self::CursorTranscript => ReferenceNativeHistoryKind::Cursor,
            Self::CrushTranscript => ReferenceNativeHistoryKind::Crush,
            Self::Scrollback => ReferenceNativeHistoryKind::Unavailable,
        }
    }

    /// The wire name of the reader, for logs and capability matrices.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ClaudeTranscript => "claude-transcript",
            Self::CodexTranscript => "codex-transcript",
            Self::OmpTranscript => "omp-transcript",
            Self::OmoTranscript => "omo-transcript",
            Self::GjcTranscript => "gjc-transcript",
            Self::PiTranscript => "pi-transcript",
            Self::CopilotTranscript => "copilot-transcript",
            Self::AntigravityTranscript => "antigravity-transcript",
            Self::KimiTranscript => "kimi-transcript",
            Self::GrokTranscript => "grok-transcript",
            Self::ClineTranscript => "cline-transcript",
            Self::OpencodeTranscript => "opencode-transcript",
            Self::CursorTranscript => "cursor-transcript",
            Self::CrushTranscript => "crush-transcript",
            Self::Scrollback => "scrollback",
        }
    }
}

/// How honestly the page's turns are sourced.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ReferenceHistoryAvailability {
    /// An exact native file was resolved for this target.
    Native,
    /// Explicit same-pane output. Disclosure required.
    Scrollback,
    /// The pane's agent holds a session it has not written yet: a conversation with zero
    /// turns, **not** a missing one.
    NotStarted,
}

/// Which provider-native reader a lane implements.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ReferenceNativeHistoryKind {
    Claude,
    Codex,
    Omp,
    Omo,
    Gjc,
    Pi,
    /// `~/.copilot/session-state/<id>.jsonl`.
    Copilot,
    /// agy's `brain/<id>/.system_generated/logs/transcript_full.jsonl`.
    Antigravity,
    /// `~/.kimi/sessions/<cwd hash>/<id>/wire.jsonl`.
    Kimi,
    /// `~/.grok/sessions/<cwd group>/<id>/updates.jsonl`.
    Grok,
    /// `~/.cline/data/sessions/<id>/<id>.messages.json`, one whole JSON document.
    Cline,
    /// Rows of the shared `~/.local/share/opencode/opencode.db` SQLite store.
    Opencode,
    /// `~/.cursor/chats/<cwd hash>/<id>/store.db`, a content-addressed SQLite blob store.
    Cursor,
    /// Rows of a per-project `<project>/.crush/crush.db` SQLite store, found through the
    /// `~/.local/share/crush/projects.json` index.
    Crush,
    /// No native reader for this registry entry today. A boundary, not a permanent denial.
    Unavailable,
}

impl ReferenceNativeHistoryKind {
    /// Map a **registry id** to its native reader.
    ///
    /// This is the only label→reader mapping the contract allows, and it is keyed on the
    /// registry id the inventory already publishes — never on a terminal title. An OmO pane
    /// whose label flips between `pi` and `claude` is routed by process/session evidence,
    /// which is why `omo` must be selected by registry id here and confirmed by the caller.
    pub fn from_registry_id(registry_id: &str) -> Self {
        match registry_id.trim().to_ascii_lowercase().as_str() {
            "claude" => Self::Claude,
            "codex" => Self::Codex,
            "omp" => Self::Omp,
            "omo" | "maho" | "mhc" => Self::Omo,
            "gjc" => Self::Gjc,
            "pi" => Self::Pi,
            "copilot" => Self::Copilot,
            // `agentIcon.ts` `AGENT_LOGO_ALIASES`: agy and cursor-agent are the same agents.
            "antigravity" | "agy" => Self::Antigravity,
            "kimi" => Self::Kimi,
            "grok" => Self::Grok,
            "cline" => Self::Cline,
            "opencode" => Self::Opencode,
            "cursor" | "cursor-agent" => Self::Cursor,
            "crush" => Self::Crush,
            _ => Self::Unavailable,
        }
    }

    /// Does this registry entry have a native reader at all?
    pub fn is_native(self) -> bool {
        !matches!(self, Self::Unavailable)
    }

    /// The wire name of the reader family.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Claude => "claude-transcript",
            Self::Codex => "codex-transcript",
            Self::Omp => "omp-transcript",
            Self::Omo => "omo-transcript",
            Self::Gjc => "gjc-transcript",
            Self::Pi => "pi-transcript",
            Self::Copilot => "copilot-transcript",
            Self::Antigravity => "antigravity-transcript",
            Self::Kimi => "kimi-transcript",
            Self::Grok => "grok-transcript",
            Self::Cline => "cline-transcript",
            Self::Opencode => "opencode-transcript",
            Self::Cursor => "cursor-transcript",
            Self::Crush => "crush-transcript",
            Self::Unavailable => "unavailable",
        }
    }
}

/// Which seat a turn's content came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ReferenceTurnRole {
    User,
    Assistant,
}

/// Whether a human typed the turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ReferenceTurnSource {
    /// Someone typed it.
    Typed,
    /// The agent's runtime put a message in the user's seat (a background-job result).
    /// It starts a turn; nobody typed it.
    Runtime,
}

/// The discriminant of [`ReferencePart`]; kept as its own enum so a part can be classified
/// without destructuring its payload.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ReferencePartKind {
    Text,
    Thinking,
    Skill,
    Tool,
    Image,
    Compact,
    Notice,
    TaskResult,
    Diff,
}

/// Evidence of skill activity, not a claim that the skill's workflow completed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReferenceSkillActivity {
    pub name: String,
    pub evidence: ReferenceSkillEvidence,
    pub status: ReferenceSkillStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ReferenceSkillEvidence {
    Invocation,
    Instructions,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ReferenceSkillStatus {
    Requested,
    Loaded,
    Failed,
}

/// One OmO background task that ended, as OmO reported it back to the agent.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReferenceTaskResult {
    pub id: String,
    /// The summary the `task` call gave it, else its name, else the agent it ran as, else its id.
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    pub status: ReferenceTaskStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turns: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_calls: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tokens: Option<u64>,
    /// The task's last answer, or why it failed.
    pub result: String,
    /// Set when `result` was cut.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result_cut: Option<bool>,
    /// Native parent call id, when the provider recorded one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_call_id: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ReferenceTaskStatus {
    Running,
    Completed,
    Failed,
    Cancelled,
    /// Unfinished work after restart or reopen. Never inferred as failed.
    Unverifiable,
}

/// Lifecycle of a tool call. Absent on a rev2 part.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ReferenceToolStatus {
    Running,
    Completed,
    Failed,
    /// A recorded native cancel, abort, or interrupt. Not failed, and not unverifiable.
    Cancelled,
    Unverifiable,
}

/// Provider-attributed token counts. Every count is omitted when the provider did not record it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReferenceTokenUsage {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_read_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write_tokens: Option<u64>,
    /// What the turn's newest model call held; the counts above add up every call.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_tokens: Option<u64>,
}

/// Turn metadata a rev3 native reader may attach from provider records.
/// Absent means the reader recorded neither a model nor usage. Page assembly does not invent it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReferenceTurnMeta {
    pub provider: ReferenceNativeHistoryKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<ReferenceTokenUsage>,
}

/// Opaque bounded payload. The ref names no host path; the owning host binds it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReferencePayloadRef {
    pub r#ref: String,
    pub byte_length: u64,
    pub digest: String,
    pub truncated: bool,
}

fn reference_boxed_option_is_none<T, B: std::ops::Deref<Target = Option<T>>>(value: &B) -> bool {
    value.is_none()
}

/// One part of a turn. The reference's `ConversationPart` union, ported field-for-field.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum ReferencePart {
    /// Prose. `phase` distinguishes an interim commentary line from the turn's answer.
    Text {
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        phase: Option<ReferenceTextPhase>,
        /// Generation-scoped part id. Omitted on a rev2 part.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
    },
    /// The agent's reasoning block; the client folds it and shows it only on request.
    Thinking {
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
    },
    /// A skill the transcript recorded on its own, beside the text it was invoked with.
    ///
    /// The pinned readers push it in three places: the shared omp/omo/gjc/pi record loop pushes
    /// one per skill a user prompt invoked (`transcript-records.ts:259`), and Codex pushes one for
    /// a completed read no tool part carries and for its explicitly selected skill
    /// (`codex.ts:241,275`). A skill the reader attached to a *tool call* stays on that call
    /// ([`ReferencePart::Tool::skill`]) and is never duplicated here.
    ///
    /// The turn's skill list draws it; the inline part list does not, because the reference
    /// filters `skill` out of the parts it renders in order (`ChatView.tsx:322`).
    Skill {
        skill: ReferenceSkillActivity,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
    },
    /// A tool call. `output_ref`/`output_size` are set when `output` was cut, so the whole
    /// output can be fetched on demand.
    Tool {
        name: String,
        summary: String,
        input: String,
        output: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        skill: Option<ReferenceSkillActivity>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        output_ref: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        output_size: Option<u64>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        images: Vec<ReferenceImageRef>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        /// Native call id. Results fold into the part with the same id.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        call_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        status: Option<ReferenceToolStatus>,
        /// Rev3 bounded output ref. `output_ref` remains the rev2 opaque ref.
        #[serde(default, skip_serializing_if = "reference_boxed_option_is_none")]
        output_payload: Box<Option<ReferencePayloadRef>>,
    },
    /// A native user image, addressed by an opaque ref and fetched on demand.
    Image {
        media_type: String,
        r#ref: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
    },
    /// The summary a compaction left; the conversation before it is what it sums up.
    Compact {
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
    },
    /// A message the agent's runtime put in the user's seat. `source` is the runtime's own
    /// name for it.
    Notice {
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        source: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
    },
    /// OmO's background tasks that ended.
    TaskResult {
        tasks: Vec<ReferenceTaskResult>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
    },
    /// A native patch. Retired: no host emits it any more, and it is still parsed so a page from
    /// an older host loads. The payload ref is opaque; it is not a host path.
    Diff {
        patch: ReferencePayloadRef,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
    },
}

impl ReferencePart {
    /// The part's discriminant.
    pub fn kind(&self) -> ReferencePartKind {
        match self {
            Self::Text { .. } => ReferencePartKind::Text,
            Self::Thinking { .. } => ReferencePartKind::Thinking,
            Self::Skill { .. } => ReferencePartKind::Skill,
            Self::Tool { .. } => ReferencePartKind::Tool,
            Self::Image { .. } => ReferencePartKind::Image,
            Self::Compact { .. } => ReferencePartKind::Compact,
            Self::Notice { .. } => ReferencePartKind::Notice,
            Self::TaskResult { .. } => ReferencePartKind::TaskResult,
            Self::Diff { .. } => ReferencePartKind::Diff,
        }
    }

    /// Does this part carry text the chat can render as prose without a fetch?
    pub fn is_inline_text(&self) -> bool {
        matches!(
            self,
            Self::Text { .. } | Self::Thinking { .. } | Self::Compact { .. }
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ReferenceTextPhase {
    Commentary,
    FinalAnswer,
}

/// An opaque image reference, fetched through the owning host.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReferenceImageRef {
    pub media_type: String,
    pub r#ref: String,
}

/// Turns a `/tree` walked away from. No page of the live conversation can reach them, so
/// they are disclosed rather than dropped in silence.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReferenceAbandonedBranch {
    pub count: u64,
    pub branches: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
}

/// One turn of a structured agent conversation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReferenceTurn {
    pub role: ReferenceTurnRole,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at: Option<String>,
    /// Last recorded assistant activity — never the next user's timestamp.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<ReferenceTurnSource>,
    pub parts: Vec<ReferencePart>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub abandoned: Option<ReferenceAbandonedBranch>,
    /// Generation-scoped turn id. Omitted when the read is unaligned.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub meta: Option<ReferenceTurnMeta>,
}

/// A position in a transcript stream: which stream, and where inside it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReferenceHistoryCursor {
    /// Identity of the transcript the cursor was minted against.
    pub stream_id: String,
    /// Byte offset inside that stream.
    pub offset: u64,
}

impl ReferenceHistoryCursor {
    /// A cursor only names a position while the stream it was minted against is still the
    /// live stream. A cursor from another stream is refused, never silently re-anchored.
    pub fn matches_stream(&self, stream_id: &str) -> bool {
        self.stream_id == stream_id
    }
}

/// The model and effort a transcript says its session runs at, spelled as the composer offers them.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReferenceSessionSelection {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
}

impl ReferenceSessionSelection {
    pub fn is_empty(&self) -> bool {
        self.model.is_none() && self.effort.is_none()
    }
}

/// One page of conversation, plus the identity the client fences it with.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReferenceHistoryPage {
    pub source: ReferenceHistorySource,
    pub availability: ReferenceHistoryAvailability,
    pub turns: Vec<ReferenceTurn>,
    /// The page before this one; `None` at the conversation's beginning or for scrollback.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<ReferenceHistoryCursor>,
    pub has_more: bool,
    /// Changes whenever the answer could. A response whose generation is not the requested
    /// one is discarded, never painted.
    pub generation: String,
    /// Required when `availability` is not `native`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unavailable_reason: Option<String>,
    /// Rev3 composer controls for this target. Absent hides every composer control.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub composer: Option<ReferenceComposerCapabilities>,
    /// What the composer controls stand at. Read by the host when it fills `composer`, never sent.
    #[serde(skip)]
    pub selection: ReferenceSessionSelection,
}

impl ReferenceHistoryPage {
    /// Are these turns a native transcript?
    pub fn is_native(&self) -> bool {
        self.availability == ReferenceHistoryAvailability::Native
    }

    /// The disclosure the UI must show, or `None` when nothing needs disclosing.
    ///
    /// Native pages disclose nothing. Everything else is labelled: a scrollback page is
    /// same-pane output, and a not-started session is a conversation with no turns yet.
    pub fn disclosure(&self) -> Option<&'static str> {
        match self.availability {
            ReferenceHistoryAvailability::Native => None,
            ReferenceHistoryAvailability::Scrollback => Some(REFERENCE_SCROLLBACK_DISCLOSURE),
            ReferenceHistoryAvailability::NotStarted => {
                Some("This session has not written a turn yet.")
            }
        }
    }

    /// May the delivery ladder ever reach `providerRead` for this page?
    ///
    /// Only a native page bound to a reader-identified provider session can be matched
    /// against a native observation. Generic sources stop at `accepted`.
    pub fn can_reach_provider_read(&self, target: &ReferenceTargetRef) -> bool {
        self.is_native() && target.has_provider_session()
    }
}

/// How a discovered model or option is applied. The client never sends a command template.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ReferenceComposerModelApply {
    #[serde(rename = "command")]
    Command,
    #[serde(rename = "agent-picker")]
    AgentPicker,
}

/// How a discovered option is applied. `start-only` cannot change a live pane.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ReferenceComposerOptionApply {
    #[serde(rename = "command")]
    Command,
    #[serde(rename = "agent-picker")]
    AgentPicker,
    #[serde(rename = "start-only")]
    StartOnly,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReferenceComposerModelChoice {
    pub id: String,
    pub label: String,
    pub efforts: Vec<String>,
    /// The model's context window in tokens; absent when its CLI does not say.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_tokens: Option<u64>,
}

/// Model controls for one target. `null` on the parent document hides them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReferenceComposerModels {
    pub current: Option<String>,
    pub choices: Vec<ReferenceComposerModelChoice>,
    pub apply: ReferenceComposerModelApply,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReferenceComposerOption {
    pub id: String,
    pub label: String,
    pub values: Vec<String>,
    pub current: Option<String>,
    pub apply: ReferenceComposerOptionApply,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReferenceSlashCommand {
    pub name: String,
    pub description: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReferenceFollowUpCapabilities {
    pub queue: bool,
    pub steer: bool,
}

/// Per-target composer controls. Missing models, options, or slash entries hide that UI.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReferenceComposerCapabilities {
    pub models: Option<ReferenceComposerModels>,
    pub options: Vec<ReferenceComposerOption>,
    pub slash_commands: Vec<ReferenceSlashCommand>,
    pub follow_up: ReferenceFollowUpCapabilities,
}

/// Anchor for a rev3 `after` query and for `nextAnchor`. `previousTurnFingerprint` is required
/// on the wire (`string | null`) and null when the anchor is the first turn the client holds.
/// Omitting it is not the same as null.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ReferenceHistoryAnchor {
    pub stream_id: String,
    pub generation: String,
    pub anchor_turn_id: String,
    pub previous_turn_fingerprint: Option<String>,
}

impl<'de> Deserialize<'de> for ReferenceHistoryAnchor {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Wire {
            stream_id: String,
            generation: String,
            anchor_turn_id: String,
            previous_turn_fingerprint: RequiredWireField<Option<String>>,
        }

        let wire = Wire::deserialize(deserializer)?;
        Ok(Self {
            stream_id: wire.stream_id,
            generation: wire.generation,
            anchor_turn_id: wire.anchor_turn_id,
            previous_turn_fingerprint: wire.previous_turn_fingerprint.0,
        })
    }
}

/// A JSON field that must be present. `Option`'s derived deserializer treats absence as
/// `None`, which would accept an anchor that omitted `previousTurnFingerprint`.
#[derive(Deserialize)]
struct RequiredWireField<T>(T);

/// Why a replacement delta cannot be applied. The response then carries a full newest page.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ReferenceHistoryResetReason {
    GenerationChanged,
    AnchorOutsideWindow,
    AnchorNotTurnStart,
    AnchorPrevMismatch,
    TooFarBehind,
    UnalignedTurns,
    NotNative,
    UnsupportedProjection,
}

/// Rev3 history read. A rev2 host never emits this; it keeps returning [`ReferenceHistoryPage`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(
    tag = "mode",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum ReferenceHistoryDeltaResponse {
    Delta {
        source: ReferenceHistorySource,
        generation: String,
        replace_from_turn_id: String,
        turns: Vec<ReferenceTurn>,
        next_anchor: ReferenceHistoryAnchor,
        tail_open: bool,
        /// Where the composer controls stand now; a delta carries no `composer`, so without this
        /// a client would keep showing the model the session ran before a change.
        #[serde(default, skip_serializing_if = "ReferenceSessionSelection::is_empty")]
        selection: ReferenceSessionSelection,
    },
    Reset {
        reason: ReferenceHistoryResetReason,
        page: ReferenceHistoryPage,
    },
}

/// Advisory frame. It carries no path, stream content, model, or transcript payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum ReferenceHistoryEvent {
    ReferenceHistoryChanged {
        target: ReferenceTargetRef,
        change_seq: String,
    },
}

/// Fork or resume. The owning host builds the argv; the client does not send one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ReferenceContinueMode {
    Fork,
    Resume,
}

/// Host-validated startup for a new pane. Not a mutation of the source pane.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum ReferenceSessionStartup {
    AgentContinue {
        agent_type: String,
        provider_session: ferryx_foundation::agent_session::AgentProviderSession,
        mode: ReferenceContinueMode,
    },
}

/// A bounded, VT-aware snapshot of the original pane.
///
/// Reading never emits input and never resizes: the mirror is fed history and asked for a
/// frame at the pane's own geometry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReferenceScreenSnapshot {
    /// Latest OSC window/icon title, parsed by the pane's VT mirror.
    #[serde(default)]
    pub title: String,
    /// Changes whenever the visible screen changes; an answer names the revision it saw.
    pub revision: String,
    pub text: String,
    pub truncated: bool,
    /// Replay gap: the reader could not reconstruct the history it was asked for.
    pub gap: bool,
    pub cols: u16,
    pub rows: u16,
}

impl ReferenceScreenSnapshot {
    /// Is this snapshot usable as the basis for a prompt answer?
    ///
    /// A gapped or truncated snapshot cannot carry a screen revision an answer may be
    /// validated against.
    pub fn is_answerable(&self) -> bool {
        !self.gap && !self.truncated && !self.text.is_empty()
    }
}

/// Which surface the submit came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ReferenceSubmitOrigin {
    Chat,
    /// The explicit terminal's own raw input path. It is deliberately not refused while an
    /// agent waits for an answer: that is how the user answers in the terminal.
    Terminal,
}

/// `POST /submit` payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReferenceSubmitPayload {
    pub text: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachment_ids: Vec<String>,
    pub origin: ReferenceSubmitOrigin,
}

/// What the caller observed about the pane's ability to stop.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ReferenceStopCapability {
    /// The pane's program handles an interrupt key. The reference sends `Escape`.
    ProviderInterrupt,
    /// The explicit terminal's deliberate signal. Kept separate from chat Stop.
    ShellSignal,
    /// The capability is unknown for this target.
    Refused,
}

impl ReferenceStopCapability {
    /// A refusal is a typed answer, not a failure to try harder.
    pub fn is_refusal(self) -> bool {
        matches!(self, Self::Refused)
    }
}

/// `POST /stop` payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReferenceStopPayload {
    pub capability: ReferenceStopCapability,
}

/// The reference's `InteractivePrompt.kind`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ReferencePromptKind {
    Question,
    Approval,
    Plan,
    Menu,
}

/// One selectable option.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReferencePromptOption {
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

/// One question of a form that asks several at once, in order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReferencePromptStep {
    pub label: String,
    pub answered: bool,
    pub current: bool,
}

/// A permission request the agent itself holds open, as its state extension reports it: the
/// structured source of an approval card. What a command prints on screen cannot change it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PendingPermission {
    pub id: String,
    pub session_id: String,
    pub permission: String,
    pub tool: String,
    /// The tool call's full input.
    pub input: serde_json::Value,
}

/// A prompt detected on the original pane's current screen.
///
/// `id` names what the prompt says and which asking of it this is: an answer names it, and
/// one whose prompt changed between the read and the click is refused instead of misfired.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReferencePrompt {
    pub id: String,
    pub agent: String,
    pub kind: ReferencePromptKind,
    pub title: String,
    pub question: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body: Option<String>,
    pub options: Vec<ReferencePromptOption>,
    pub multi_select: bool,
    /// Index of the "type your own answer" option, when the menu has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub custom_option_index: Option<u32>,
    /// A question queued while the agent keeps working.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queued: Option<ReferencePromptQueueState>,
    /// The questions of a form that asks several at once, in order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub steps: Vec<ReferencePromptStep>,
    /// The last-resort card for a blocked pane no reader knows: answered with its own
    /// buttons only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback: Option<bool>,
    /// `outcomeUnknown` when the durable row for this card carries a claim whose write may not
    /// have happened. A surface that shows the card must not offer a second answer then, and the
    /// phone needs this to say so: it is the same value `AgentPromptView` carries. Absent when
    /// the card has no durable row or the row's attempt settled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answer_status: Option<String>,
}

impl ReferencePrompt {
    /// The option indices a typed number may pick, in the order the agent shows them.
    pub fn selectable_indices(&self) -> Vec<usize> {
        (0..self.options.len())
            .filter(|index| Some(*index as u32) != self.custom_option_index)
            .collect()
    }

    /// Does an answer to this prompt need an explicit confirm before it goes out?
    ///
    /// A typed message that picks an approval's, a plan's or a menu's option could act on a
    /// stray "yes" or "1". A tap on an option in the card is explicit already.
    pub fn needs_confirmation(&self, answer: &ReferencePromptAnswer) -> bool {
        matches!(
            self.kind,
            ReferencePromptKind::Approval | ReferencePromptKind::Plan | ReferencePromptKind::Menu
        ) && answer.option_index.is_some()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ReferencePromptQueueState {
    /// Collapsed: a message typed in the chat still goes to the agent.
    Collapsed,
    /// Open in the terminal: the queue holds the input, so the chat sends nothing until it
    /// is answered or closed.
    Open,
}

/// The user's answer. Exactly one of `option_index` / `option_indices` / `custom_text`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReferencePromptAnswer {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub option_index: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub option_indices: Option<Vec<u32>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub custom_text: Option<String>,
}

impl ReferencePromptAnswer {
    /// How many of the three mutually exclusive shapes were set.
    pub fn variant_count(&self) -> usize {
        usize::from(self.option_index.is_some())
            + usize::from(self.option_indices.is_some())
            + usize::from(self.custom_text.is_some())
    }

    /// Is this exactly one answer shape?
    ///
    /// Zero shapes is an empty answer; two or more is ambiguous and must be refused rather
    /// than resolved by precedence.
    pub fn is_single_choice(&self) -> bool {
        self.variant_count() == 1
    }
}

/// `POST /answer` payload. Binds the answer to the exact card the user saw.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReferencePromptAnswerPayload {
    pub prompt_id: String,
    /// The screen revision the card was rendered from. The current screen is re-read
    /// immediately before the serialized answer keys; a changed screen is refused.
    pub screen_revision: String,
    pub answer: ReferencePromptAnswer,
}

/// One step of a key sequence that answers a prompt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReferenceKeyStep {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub keys: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
}

impl ReferenceKeyStep {
    /// A step that types literal text.
    pub fn typed(text: impl Into<String>) -> Self {
        Self {
            keys: Vec::new(),
            text: Some(text.into()),
        }
    }

    /// A step that presses named keys.
    pub fn keys<K: Into<String>>(keys: impl IntoIterator<Item = K>) -> Self {
        Self {
            keys: keys.into_iter().map(Into::into).collect(),
            text: None,
        }
    }

    /// Does this step do anything at all?
    pub fn is_effective(&self) -> bool {
        !self.keys.is_empty() || self.text.as_deref().is_some_and(|text| !text.is_empty())
    }
}

/// `POST /files` payload: a bounded file staged on the **owning** host.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReferenceFileStagePayload {
    pub name: String,
    pub media_type: AttachmentMediaType,
    pub size_bytes: u64,
    pub content_base64: String,
}

/// A staged file, as the chat refers to it.
///
/// `receipt` is the existing owner-private [`AttachmentReceipt`] — the contract adds no
/// second receipt type. `mention_text` is the editable `@path ` text that reaches the
/// agent through the ordinary submit path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReferenceFileReceipt {
    pub receipt: AttachmentReceipt,
    pub display_name: String,
    pub mention_text: String,
}

impl ReferenceFileReceipt {
    /// The `@path ` mention for a staged file: plain text the user can still edit before
    /// sending, never an opaque managed-turn attachment.
    pub fn mention_for(path: &str) -> String {
        format!("@{path} ")
    }
}

/// Where a delivery stage sits on the ladder: staged < accepted < providerRead.
pub fn reference_stage_rank(stage: DeliveryStage) -> u8 {
    match stage {
        DeliveryStage::Staged => 0,
        DeliveryStage::Accepted => 1,
        DeliveryStage::ProviderRead => 2,
    }
}

/// Has the delivery reached at least `floor`?
///
/// Callers ask this instead of comparing variants, so a later stage inserted into the ladder
/// cannot silently pass an equality check written against today's two variants.
pub fn reference_stage_at_least(stage: DeliveryStage, floor: DeliveryStage) -> bool {
    reference_stage_rank(stage) >= reference_stage_rank(floor)
}

/// The reference-chat route for one session, e.g. `/api/v1/reference-chat/abc/history`.
pub fn reference_chat_route(session_id: &str, suffix: &str) -> String {
    let suffix = suffix.trim_matches('/');
    if suffix.is_empty() {
        format!("{REFERENCE_CHAT_ROUTE_PREFIX}/{session_id}")
    } else {
        format!("{REFERENCE_CHAT_ROUTE_PREFIX}/{session_id}/{suffix}")
    }
}

/// The error code that means "the mutation may have happened, and we cannot tell".
///
/// The accept-then-unknown idiom: a writer deadline or a transport loss **after** the write
/// was dispatched is not a failure to retry automatically. The pending record is held until
/// the caller resolves it.
pub const REFERENCE_OUTCOME_UNKNOWN_CODE: &str = "OPERATION_OUTCOME_UNKNOWN";

/// Rev3 capability: the history route accepts an `after` anchor and may return a replacement delta.
pub const REFERENCE_HISTORY_DELTA_V1: &str = "referenceHistoryDeltaV1";

/// Rev3 capability: the owning host serves a bounded payload for an opaque output or diff ref.
pub const REFERENCE_PAYLOAD_V1: &str = "referencePayloadV1";

/// Capability: the owning host resolves opaque transcript image refs into decoded bytes.
pub const REFERENCE_IMAGE_V1_CAPABILITY: &str = "referenceImageV1";

/// Capability: the owning host searches relative workspace files inside the pane's working directory.
pub const REFERENCE_WORKSPACE_FILES_V1_CAPABILITY: &str = "referenceWorkspaceFilesV1";

/// Capability: the owning host keeps a pane's queued chat messages and types them itself.
pub const REFERENCE_SEND_QUEUE_V1: &str = "sendQueueV1";

/// `cursor` and `after` together are not a query. Callers surface this as `INVALID_REQUEST`.
pub const REFERENCE_HISTORY_CURSOR_AND_AFTER: &str = "INVALID_REQUEST";

/// Does this wire error code mean the outcome is unknown?
pub fn reference_is_outcome_unknown(code: &str) -> bool {
    code == REFERENCE_OUTCOME_UNKNOWN_CODE
}

/// The durable draft key for a target, mirroring `drafts.ts`'s `draftKey`.
///
/// Owner-scoped: two panes on the same host with the same session id but a different daemon
/// incarnation are different drafts.
pub fn reference_draft_key(target: &ReferenceTargetRef) -> String {
    format!(
        "{}|{}|{}|{}",
        target.target.host_id,
        target.target.owner_id,
        target.target.epoch.0,
        target.target.backend_session_id
    )
}

/// Parse one native history family's bytes into turns.
///
/// Implemented by the family lanes (tasks 17–21) and the shared dispatcher (task 2). A lane
/// handles exactly one [`ReferenceNativeHistoryKind`]; `Unavailable` is an error, never an
/// empty success, because an empty success would be read as "this session has no turns".
pub type ReferenceHistoryParser =
    fn(kind: ReferenceNativeHistoryKind, text: &str) -> Result<Vec<ReferenceTurn>, String>;

/// Detect a structured prompt on a screen.
///
/// Implemented by the detector families (tasks 22–26) and dispatched by task 9. `agent` is
/// the registry id; a detector must not claim a provider the reference does not name.
pub type ReferencePromptDetector = fn(agent: &str, screen: &str) -> Option<ReferencePrompt>;

/// Turn an answer into the keys that answer the prompt on the original pane.
pub type ReferenceAnswerPlanner = fn(
    prompt: &ReferencePrompt,
    answer: &ReferencePromptAnswer,
) -> Result<Vec<ReferenceKeyStep>, String>;

#[cfg(test)]
mod tests {
    use super::*;
    use ferryx_foundation::scoped_contracts::Epoch;
    use serde_json::json;

    fn target() -> TargetRef {
        TargetRef {
            host_id: "host-a".into(),
            owner_id: "owner-a".into(),
            epoch: Epoch(u64::MAX),
            backend_session_id: "sess-1".into(),
        }
    }

    fn roundtrip<T: serde::de::DeserializeOwned + serde::Serialize>(wire: serde_json::Value) {
        // Given expected machine JSON, when decoded/encoded, then its shape is exact.
        let dto: T = serde_json::from_value(wire.clone()).unwrap();
        assert_eq!(serde_json::to_value(dto).unwrap(), wire);
    }

    #[test]
    fn reference_target_roundtrips_with_and_without_provider_session() {
        roundtrip::<ReferenceTargetRef>(json!({
            "hostId": "host-a", "ownerId": "owner-a",
            "epoch": u64::MAX.to_string(), "backendSessionId": "sess-1"
        }));
        roundtrip::<ReferenceTargetRef>(json!({
            "hostId": "host-a", "ownerId": "owner-a",
            "epoch": u64::MAX.to_string(), "backendSessionId": "sess-1",
            "providerSessionId": "provider-7"
        }));
    }

    #[test]
    fn target_without_provider_session_can_never_claim_provider_read() {
        let bare = ReferenceTargetRef::without_provider_session(target());
        let bound = ReferenceTargetRef::with_provider_session(target(), "provider-7");
        assert!(!bare.has_provider_session());
        assert!(bound.has_provider_session());
        assert!(!ReferenceTargetRef::with_provider_session(target(), "   ").has_provider_session());
    }

    #[test]
    fn history_page_discloses_every_non_native_source() {
        let native = ReferenceHistoryPage {
            source: ReferenceHistorySource::ClaudeTranscript,
            availability: ReferenceHistoryAvailability::Native,
            turns: vec![],
            cursor: None,
            has_more: false,
            generation: "g1".into(),
            unavailable_reason: None,

            composer: None,
            selection: Default::default(),
        };
        assert!(native.is_native());
        assert_eq!(native.disclosure(), None);
        assert!(native
            .can_reach_provider_read(&ReferenceTargetRef::with_provider_session(target(), "p")));
        assert!(!native
            .can_reach_provider_read(&ReferenceTargetRef::without_provider_session(target())));

        let scrollback = ReferenceHistoryPage {
            source: ReferenceHistorySource::Scrollback,
            availability: ReferenceHistoryAvailability::Scrollback,
            turns: vec![],
            cursor: None,
            has_more: false,
            generation: "g1".into(),
            unavailable_reason: Some("no native reader".into()),

            composer: None,
            selection: Default::default(),
        };
        assert!(!scrollback.is_native());
        assert_eq!(
            scrollback.disclosure(),
            Some(REFERENCE_SCROLLBACK_DISCLOSURE)
        );
        assert!(!scrollback
            .can_reach_provider_read(&ReferenceTargetRef::with_provider_session(target(), "p")));

        let not_started = ReferenceHistoryPage {
            availability: ReferenceHistoryAvailability::NotStarted,
            source: ReferenceHistorySource::OmoTranscript,
            turns: vec![],
            cursor: None,
            has_more: false,
            generation: "g1".into(),
            unavailable_reason: None,

            composer: None,
            selection: Default::default(),
        };
        assert!(not_started.disclosure().is_some());
    }

    #[test]
    fn history_page_roundtrips_with_source_availability_and_cursor() {
        roundtrip::<ReferenceHistoryPage>(json!({
            "source": "pi-transcript",
            "availability": "native",
            "turns": [{"role": "assistant", "parts": [{"kind": "thinking", "text": "hmm"}]}],
            "cursor": {"streamId": "dev:ino", "offset": 4096},
            "hasMore": true,
            "generation": "gen-9"
        }));
        roundtrip::<ReferenceHistoryPage>(json!({
            "source": "scrollback",
            "availability": "scrollback",
            "turns": [],
            "hasMore": false,
            "generation": "gen-1",
            "unavailableReason": "no native reader for this pane"
        }));
    }

    #[test]
    fn cursor_from_another_stream_is_refused() {
        let cursor = ReferenceHistoryCursor {
            stream_id: "dev:ino".into(),
            offset: 4096,
        };
        assert!(cursor.matches_stream("dev:ino"));
        assert!(!cursor.matches_stream("dev:other"));
        roundtrip::<ReferenceHistoryCursor>(json!({"streamId": "dev:ino", "offset": 4096}));
    }

    #[test]
    fn every_part_variant_roundtrips_and_reports_its_kind() {
        let cases: Vec<(serde_json::Value, ReferencePartKind)> = vec![
            (
                json!({"kind": "text", "text": "hi"}),
                ReferencePartKind::Text,
            ),
            (
                json!({"kind": "text", "text": "hi", "phase": "finalAnswer"}),
                ReferencePartKind::Text,
            ),
            (
                json!({"kind": "thinking", "text": "hmm"}),
                ReferencePartKind::Thinking,
            ),
            (
                json!({"kind": "skill", "skill": {
                    "name": "frontend", "evidence": "instructions", "status": "loaded",
                    "path": "/Users/dev/.agents/skills/frontend/SKILL.md"}}),
                ReferencePartKind::Skill,
            ),
            (
                json!({"kind": "tool", "name": "read", "summary": "s", "input": "i", "output": "o"}),
                ReferencePartKind::Tool,
            ),
            (
                json!({"kind": "tool", "name": "read", "summary": "s", "input": "i", "output": "cut",
                       "error": true, "outputRef": "ref-1", "outputSize": 900}),
                ReferencePartKind::Tool,
            ),
            (
                json!({"kind": "image", "mediaType": "image/png", "ref": "img-1"}),
                ReferencePartKind::Image,
            ),
            (
                json!({"kind": "compact", "text": "summary"}),
                ReferencePartKind::Compact,
            ),
            (
                json!({"kind": "notice", "text": "job done", "source": "async-result"}),
                ReferencePartKind::Notice,
            ),
            (
                json!({"kind": "taskResult", "tasks": [{
                    "id": "t1", "title": "task one", "status": "completed", "result": "ok"}]}),
                ReferencePartKind::TaskResult,
            ),
        ];
        for (wire, kind) in cases {
            let part: ReferencePart = serde_json::from_value(wire.clone()).unwrap();
            assert_eq!(part.kind(), kind, "kind mismatch for {wire}");
            assert_eq!(serde_json::to_value(&part).unwrap(), wire);
        }
        assert!(
            serde_json::from_value::<ReferencePart>(json!({"kind": "video", "ref": "x"})).is_err()
        );
    }

    #[test]
    fn a_standalone_skill_part_carries_the_pinned_activity_and_stays_out_of_inline_prose() {
        // The pinned `ConversationPart` has a `skill` variant beside the tool-attached one
        // (`shared/protocol.ts`); the turn's skill list draws it, the prose path does not.
        let document = json!({
            "kind": "skill",
            "skill": {
                "name": "lonely", "evidence": "instructions", "status": "loaded",
                "path": "/Users/dev/.claude/skills/lonely/SKILL.md"
            }
        });
        let part: ReferencePart =
            serde_json::from_value(document.clone()).expect("the pinned skill part decodes");
        assert_eq!(part.kind(), ReferencePartKind::Skill);
        assert!(!part.is_inline_text(), "a chip is not prose");
        let ReferencePart::Skill { skill, .. } = &part else {
            panic!("the part is the skill variant, got {:?}", part.kind());
        };
        assert_eq!(skill.name, "lonely");
        assert_eq!(skill.evidence, ReferenceSkillEvidence::Instructions);
        assert_eq!(skill.status, ReferenceSkillStatus::Loaded);
        assert_eq!(
            skill.path.as_deref(),
            Some("/Users/dev/.claude/skills/lonely/SKILL.md")
        );
        assert_eq!(serde_json::to_value(&part).unwrap(), document);

        // An invocation chip names a skill with no document: a real shape, not a placeholder.
        let invocation = json!({
            "kind": "skill",
            "skill": {"name": "debugging", "evidence": "invocation", "status": "requested"}
        });
        roundtrip::<ReferencePart>(invocation);

        // A skill part with no activity at all is not a shape the contract allows.
        assert!(serde_json::from_value::<ReferencePart>(json!({"kind": "skill"})).is_err());
    }

    #[test]
    fn turn_carries_abandoned_branches_and_runtime_source() {
        roundtrip::<ReferenceTurn>(json!({
            "role": "user", "source": "runtime", "parts": [{"kind": "text", "text": "job"}],
            "abandoned": {"count": 3, "branches": 1, "summary": "walked away"}
        }));
        roundtrip::<ReferenceTurn>(json!({"role": "assistant", "parts": []}));
    }

    #[test]
    fn screen_snapshot_is_answerable_only_when_complete() {
        let good = ReferenceScreenSnapshot {
            title: String::new(),
            revision: "r1".into(),
            text: "Do you want to proceed?".into(),
            truncated: false,
            gap: false,
            cols: 80,
            rows: 24,
        };
        assert!(good.is_answerable());
        for broken in [
            ReferenceScreenSnapshot {
                gap: true,
                ..good.clone()
            },
            ReferenceScreenSnapshot {
                truncated: true,
                ..good.clone()
            },
            ReferenceScreenSnapshot {
                text: String::new(),
                ..good.clone()
            },
        ] {
            assert!(!broken.is_answerable());
        }
    }

    #[test]
    fn submit_and_stop_payloads_roundtrip() {
        roundtrip::<ReferenceSubmitPayload>(json!({
            "text": "hello", "attachmentIds": ["a1"], "origin": "chat"}));
        roundtrip::<ReferenceSubmitPayload>(json!({"text": "hello", "origin": "terminal"}));
        roundtrip::<ReferenceStopPayload>(json!({"capability": "providerInterrupt"}));
        roundtrip::<ReferenceStopPayload>(json!({"capability": "refused"}));
        assert!(ReferenceStopCapability::Refused.is_refusal());
        assert!(!ReferenceStopCapability::ProviderInterrupt.is_refusal());
        assert!(!ReferenceStopCapability::ShellSignal.is_refusal());
    }

    #[test]
    fn prompt_answer_requires_exactly_one_shape() {
        roundtrip::<ReferencePromptAnswerPayload>(json!({
            "promptId": "p1", "screenRevision": "r1", "answer": {"optionIndex": 0}}));
        assert!(ReferencePromptAnswer {
            option_index: Some(0),
            ..Default::default()
        }
        .is_single_choice());
        assert!(ReferencePromptAnswer {
            option_indices: Some(vec![0, 2]),
            ..Default::default()
        }
        .is_single_choice());
        assert!(ReferencePromptAnswer {
            custom_text: Some("mine".into()),
            ..Default::default()
        }
        .is_single_choice());
        assert!(!ReferencePromptAnswer::default().is_single_choice());
        assert_eq!(ReferencePromptAnswer::default().variant_count(), 0);
        let ambiguous = ReferencePromptAnswer {
            option_index: Some(0),
            custom_text: Some("mine".into()),
            ..Default::default()
        };
        assert_eq!(ambiguous.variant_count(), 2);
        assert!(!ambiguous.is_single_choice());
    }

    #[test]
    fn prompt_confirmation_applies_only_to_option_picks_on_risky_kinds() {
        let mut prompt = ReferencePrompt {
            id: "p1".into(),
            agent: "claude".into(),
            kind: ReferencePromptKind::Approval,
            title: "Ready?".into(),
            question: "Ready?".into(),
            body: None,
            options: vec![
                ReferencePromptOption {
                    label: "Yes".into(),
                    description: None,
                },
                ReferencePromptOption {
                    label: "No".into(),
                    description: None,
                },
                ReferencePromptOption {
                    label: "Other".into(),
                    description: None,
                },
            ],
            multi_select: false,
            custom_option_index: Some(2),
            queued: None,
            steps: vec![],
            fallback: None,
            answer_status: None,
        };
        let pick = ReferencePromptAnswer {
            option_index: Some(0),
            ..Default::default()
        };
        let typed = ReferencePromptAnswer {
            custom_text: Some("sure".into()),
            ..Default::default()
        };
        assert!(prompt.needs_confirmation(&pick));
        assert!(!prompt.needs_confirmation(&typed));
        prompt.kind = ReferencePromptKind::Question;
        assert!(!prompt.needs_confirmation(&pick));
        prompt.kind = ReferencePromptKind::Menu;
        assert!(prompt.needs_confirmation(&pick));
        assert_eq!(prompt.selectable_indices(), vec![0, 1]);
    }

    #[test]
    fn answer_status_is_optional_on_the_wire_and_absent_when_unset() {
        // The phone's parser reads `answerStatus` off this card; it must be absent, not null, when
        // the durable row has no unresolved claim, so an older surface sees the same shape.
        let mut prompt = ReferencePrompt {
            id: "p1".into(),
            agent: "claude".into(),
            kind: ReferencePromptKind::Question,
            title: "Q".into(),
            question: "Q".into(),
            body: None,
            options: vec![ReferencePromptOption {
                label: "Yes".into(),
                description: None,
            }],
            multi_select: false,
            custom_option_index: None,
            queued: None,
            steps: vec![],
            fallback: None,
            answer_status: None,
        };
        let wire = serde_json::to_value(&prompt).unwrap();
        assert!(
            wire.get("answerStatus").is_none(),
            "unset status is omitted: {wire}"
        );
        // A card decoded without the field is the same card, so older writers still parse.
        let decoded: ReferencePrompt = serde_json::from_value(wire.clone()).unwrap();
        assert_eq!(decoded, prompt);
        prompt.answer_status = Some("outcomeUnknown".into());
        assert_eq!(
            serde_json::to_value(&prompt).unwrap()["answerStatus"],
            serde_json::json!("outcomeUnknown")
        );
    }

    #[test]
    fn key_steps_reject_empty_steps() {
        assert!(ReferenceKeyStep::keys(["Enter"]).is_effective());
        assert!(ReferenceKeyStep::typed("2").is_effective());
        assert!(!ReferenceKeyStep::typed("").is_effective());
        assert!(!ReferenceKeyStep {
            keys: vec![],
            text: None
        }
        .is_effective());
        roundtrip::<ReferenceKeyStep>(json!({"keys": ["Enter"]}));
        roundtrip::<ReferenceKeyStep>(json!({"text": "2"}));
    }

    #[test]
    fn file_receipt_reuses_the_scoped_attachment_receipt() {
        let wire = json!({
            "receipt": {"hostId": "h", "attachmentId": "opaque-1", "sha256": "hash",
                        "sizeBytes": 12, "mediaType": "image/png"},
            "displayName": "shot.png", "mentionText": "@/tmp/opaque-1 "
        });
        roundtrip::<ReferenceFileReceipt>(wire);
        roundtrip::<ReferenceFileStagePayload>(json!({
            "name": "shot.png", "mediaType": "image/png", "sizeBytes": 12, "contentBase64": "AAA="}));
        assert_eq!(
            ReferenceFileReceipt::mention_for("/tmp/opaque-1"),
            "@/tmp/opaque-1 "
        );
    }

    #[test]
    fn delivery_ladder_ranks_stages_in_order() {
        assert!(reference_stage_at_least(
            DeliveryStage::Accepted,
            DeliveryStage::Staged
        ));
        assert!(reference_stage_at_least(
            DeliveryStage::ProviderRead,
            DeliveryStage::Accepted
        ));
        assert!(reference_stage_at_least(
            DeliveryStage::Staged,
            DeliveryStage::Staged
        ));
        assert!(!reference_stage_at_least(
            DeliveryStage::Staged,
            DeliveryStage::Accepted
        ));
        assert!(!reference_stage_at_least(
            DeliveryStage::Accepted,
            DeliveryStage::ProviderRead
        ));
        assert_eq!(reference_stage_rank(DeliveryStage::Staged), 0);
        assert_eq!(reference_stage_rank(DeliveryStage::ProviderRead), 2);
    }

    #[test]
    fn registry_ids_map_to_native_readers_without_guessing() {
        assert_eq!(
            ReferenceNativeHistoryKind::from_registry_id("claude"),
            ReferenceNativeHistoryKind::Claude
        );
        assert_eq!(
            ReferenceNativeHistoryKind::from_registry_id("  Codex "),
            ReferenceNativeHistoryKind::Codex
        );
        assert_eq!(
            ReferenceNativeHistoryKind::from_registry_id("omp"),
            ReferenceNativeHistoryKind::Omp
        );
        assert_eq!(
            ReferenceNativeHistoryKind::from_registry_id("omo"),
            ReferenceNativeHistoryKind::Omo
        );
        assert_eq!(
            ReferenceNativeHistoryKind::from_registry_id("maho"),
            ReferenceNativeHistoryKind::Omo
        );
        assert_eq!(
            ReferenceNativeHistoryKind::from_registry_id("mhc"),
            ReferenceNativeHistoryKind::Omo
        );
        assert_eq!(
            ReferenceNativeHistoryKind::from_registry_id("gjc"),
            ReferenceNativeHistoryKind::Gjc
        );
        assert_eq!(
            ReferenceNativeHistoryKind::from_registry_id("pi"),
            ReferenceNativeHistoryKind::Pi
        );
        for (registry, kind) in [
            ("copilot", ReferenceNativeHistoryKind::Copilot),
            ("antigravity", ReferenceNativeHistoryKind::Antigravity),
            ("agy", ReferenceNativeHistoryKind::Antigravity),
            ("kimi", ReferenceNativeHistoryKind::Kimi),
            ("grok", ReferenceNativeHistoryKind::Grok),
            ("cline", ReferenceNativeHistoryKind::Cline),
            ("opencode", ReferenceNativeHistoryKind::Opencode),
            ("cursor", ReferenceNativeHistoryKind::Cursor),
            ("cursor-agent", ReferenceNativeHistoryKind::Cursor),
            ("crush", ReferenceNativeHistoryKind::Crush),
        ] {
            assert_eq!(
                ReferenceNativeHistoryKind::from_registry_id(registry),
                kind,
                "{registry}"
            );
        }
        // No reader: aider binds no session id, droid records are unsettled.
        for unknown in ["mimo-code", "aider", "droid", "prime-agent", "openclaw", ""] {
            assert_eq!(
                ReferenceNativeHistoryKind::from_registry_id(unknown),
                ReferenceNativeHistoryKind::Unavailable,
                "{unknown} must not claim a native reader"
            );
        }
        assert!(!ReferenceNativeHistoryKind::Unavailable.is_native());
        assert!(ReferenceNativeHistoryKind::Pi.is_native());
        assert_eq!(
            ReferenceHistorySource::PiTranscript.native_kind(),
            ReferenceNativeHistoryKind::Pi
        );
        assert_eq!(
            ReferenceHistorySource::Scrollback.native_kind(),
            ReferenceNativeHistoryKind::Unavailable
        );
        assert_eq!(
            ReferenceHistorySource::GjcTranscript.as_str(),
            "gjc-transcript"
        );
        assert_eq!(REFERENCE_NATIVE_HISTORY_KINDS, 14);
    }

    #[test]
    fn history_source_wire_names_match_the_upstream_readers() {
        let cases = [
            (
                ReferenceHistorySource::ClaudeTranscript,
                "claude-transcript",
            ),
            (ReferenceHistorySource::CodexTranscript, "codex-transcript"),
            (ReferenceHistorySource::OmpTranscript, "omp-transcript"),
            (ReferenceHistorySource::OmoTranscript, "omo-transcript"),
            (ReferenceHistorySource::GjcTranscript, "gjc-transcript"),
            (ReferenceHistorySource::PiTranscript, "pi-transcript"),
            (
                ReferenceHistorySource::CopilotTranscript,
                "copilot-transcript",
            ),
            (
                ReferenceHistorySource::AntigravityTranscript,
                "antigravity-transcript",
            ),
            (ReferenceHistorySource::KimiTranscript, "kimi-transcript"),
            (ReferenceHistorySource::GrokTranscript, "grok-transcript"),
            (ReferenceHistorySource::ClineTranscript, "cline-transcript"),
            (
                ReferenceHistorySource::OpencodeTranscript,
                "opencode-transcript",
            ),
            (
                ReferenceHistorySource::CursorTranscript,
                "cursor-transcript",
            ),
            (ReferenceHistorySource::CrushTranscript, "crush-transcript"),
            (ReferenceHistorySource::Scrollback, "scrollback"),
        ];
        for (source, name) in cases {
            assert_eq!(serde_json::to_value(source).unwrap(), json!(name));
            assert_eq!(source.as_str(), name);
            roundtrip::<ReferenceHistorySource>(json!(name));
            let expected_kind = if source == ReferenceHistorySource::Scrollback {
                "unavailable"
            } else {
                name
            };
            assert_eq!(source.native_kind().as_str(), expected_kind);
        }
        roundtrip::<ReferenceNativeHistoryKind>(json!("unavailable"));
        assert_eq!(
            serde_json::to_value(ReferenceHistoryAvailability::NotStarted).unwrap(),
            json!("notStarted")
        );
    }

    #[test]
    fn routes_and_unknown_outcome_helpers() {
        assert_eq!(
            reference_chat_route("s1", "history"),
            "/api/v1/reference-chat/s1/history"
        );
        assert_eq!(
            reference_chat_route("s1", "/files/f1"),
            "/api/v1/reference-chat/s1/files/f1"
        );
        assert_eq!(reference_chat_route("s1", ""), "/api/v1/reference-chat/s1");
        assert!(reference_is_outcome_unknown(REFERENCE_OUTCOME_UNKNOWN_CODE));
        assert!(!reference_is_outcome_unknown("TIMEOUT"));
    }

    #[test]
    fn draft_key_is_owner_and_epoch_scoped() {
        let base = ReferenceTargetRef::without_provider_session(target());
        let other_epoch = ReferenceTargetRef::without_provider_session(TargetRef {
            epoch: Epoch(7),
            ..target()
        });
        let other_owner = ReferenceTargetRef::without_provider_session(TargetRef {
            owner_id: "owner-b".into(),
            ..target()
        });
        assert_ne!(
            reference_draft_key(&base),
            reference_draft_key(&other_epoch)
        );
        assert_ne!(
            reference_draft_key(&base),
            reference_draft_key(&other_owner)
        );
        let bound = ReferenceTargetRef::with_provider_session(target(), "p9");
        assert_eq!(reference_draft_key(&base), reference_draft_key(&bound));
    }

    #[test]
    fn rev2_page_is_unchanged_when_rev3_fields_are_absent() {
        let wire = json!({
            "source": "pi-transcript",
            "availability": "native",
            "turns": [{"role": "assistant", "parts": [{"kind": "thinking", "text": "hmm"}]}],
            "cursor": {"streamId": "dev:ino", "offset": 4096},
            "hasMore": true,
            "generation": "gen-9"
        });
        roundtrip::<ReferenceHistoryPage>(wire.clone());
        let page: ReferenceHistoryPage = serde_json::from_value(wire.clone()).unwrap();
        assert!(page.composer.is_none());
        assert!(page.turns[0].id.is_none());
        assert!(page.turns[0].meta.is_none());
        let rendered = serde_json::to_string(&page).unwrap();
        for key in [
            "composer",
            "callId",
            "outputPayload",
            "parentCallId",
            "\"id\"",
        ] {
            assert!(
                !rendered.contains(key),
                "{key} leaked into a rev2 page: {rendered}"
            );
        }
        assert_eq!(REFERENCE_HISTORY_DELTA_V1, "referenceHistoryDeltaV1");
        assert_eq!(REFERENCE_PAYLOAD_V1, "referencePayloadV1");
        assert_eq!(REFERENCE_IMAGE_V1_CAPABILITY, "referenceImageV1");
        assert_eq!(
            REFERENCE_WORKSPACE_FILES_V1_CAPABILITY,
            "referenceWorkspaceFilesV1"
        );
        assert_eq!(
            ferryx_foundation::agent_session::TERMINAL_CONTINUE_CAPABILITY,
            "terminalContinueV1"
        );
        assert_eq!(REFERENCE_HISTORY_CURSOR_AND_AFTER, "INVALID_REQUEST");
    }

    #[test]
    fn rev3_optional_fields_round_trip_and_absent_fields_are_omitted() {
        let wire = json!({
            "source": "claude-transcript",
            "availability": "native",
            "turns": [{
                "role": "assistant",
                "id": "turn-1",
                "meta": {
                    "provider": "claude",
                    "model": "opus",
                    "usage": {"inputTokens": 3, "outputTokens": 4}
                },
                "parts": [
                    {
                        "kind": "tool",
                        "name": "read",
                        "summary": "s",
                        "input": "i",
                        "output": "cut",
                        "id": "part-1",
                        "callId": "call-1",
                        "status": "running",
                        "outputPayload": {
                            "ref": "out-1",
                            "byteLength": 90,
                            "digest": "abc",
                            "truncated": true
                        }
                    },
                    {
                        "kind": "taskResult",
                        "id": "tasks",
                        "tasks": [{
                            "id": "task-1",
                            "title": "audit",
                            "status": "unverifiable",
                            "result": "restarted",
                            "parentCallId": "call-9"
                        }]
                    },
                    {
                        "kind": "diff",
                        "id": "diff-1",
                        "patch": {
                            "ref": "patch-1",
                            "byteLength": 12,
                            "digest": "def",
                            "truncated": false
                        }
                    }
                ]
            }],
            "hasMore": false,
            "generation": "gen-3",
            "composer": {
                "models": {
                    "current": "opus",
                    "choices": [{"id": "opus", "label": "Opus", "efforts": ["low", "high"]}],
                    "apply": "command"
                },
                "options": [{
                    "id": "effort",
                    "label": "Effort",
                    "values": ["low", "high"],
                    "current": null,
                    "apply": "agent-picker"
                }],
                "slashCommands": [{"name": "model", "description": null}],
                "followUp": {"queue": true, "steer": false}
            }
        });
        roundtrip::<ReferenceHistoryPage>(wire);

        roundtrip::<ReferenceHistoryEvent>(json!({
            "type": "referenceHistoryChanged",
            "target": {
                "hostId": "host-a",
                "ownerId": "owner-a",
                "epoch": u64::MAX.to_string(),
                "backendSessionId": "sess-1"
            },
            "changeSeq": "7"
        }));
        roundtrip::<ReferenceHistoryAnchor>(json!({
            "streamId": "dev:ino",
            "generation": "gen-3",
            "anchorTurnId": "turn-1",
            "previousTurnFingerprint": null
        }));
        roundtrip::<ReferenceHistoryDeltaResponse>(json!({
            "mode": "delta",
            "source": "claude-transcript",
            "generation": "gen-3",
            "replaceFromTurnId": "turn-1",
            "turns": [{"role": "assistant", "id": "turn-1", "parts": []}],
            "nextAnchor": {
                "streamId": "dev:ino",
                "generation": "gen-3",
                "anchorTurnId": "turn-1",
                "previousTurnFingerprint": "fp"
            },
            "tailOpen": true
        }));
        roundtrip::<ReferenceHistoryDeltaResponse>(json!({
            "mode": "reset",
            "reason": "anchorOutsideWindow",
            "page": {
                "source": "scrollback",
                "availability": "scrollback",
                "turns": [],
                "hasMore": false,
                "generation": "gen-1",
                "unavailableReason": "no native reader"
            }
        }));
        roundtrip::<ReferenceSessionStartup>(json!({
            "kind": "agentContinue",
            "agentType": "claude",
            "providerSession": {"key": "session_id", "id": "native-1"},
            "mode": "fork"
        }));
    }

    #[test]
    fn malformed_rev3_values_are_refused() {
        assert!(serde_json::from_value::<ReferencePart>(json!({
            "kind": "tool", "name": "read", "summary": "s", "input": "i", "output": "o", "status": "pending"
        })).is_err());
        let cancelled: ReferencePart = serde_json::from_value(json!({
            "kind": "tool", "name": "read", "summary": "s", "input": "i", "output": "o", "status": "cancelled"
        }))
        .expect("cancelled is a tool status");
        assert!(matches!(
            cancelled,
            ReferencePart::Tool {
                status: Some(ReferenceToolStatus::Cancelled),
                ..
            }
        ));
        assert!(serde_json::to_string(&cancelled)
            .unwrap()
            .contains("\"status\":\"cancelled\""));
        assert!(serde_json::from_value::<ReferencePart>(json!({
            "kind": "taskResult", "tasks": [{"id": "t", "title": "t", "status": "unknown", "result": "x"}]
        })).is_err());
        assert!(serde_json::from_value::<ReferencePart>(json!({
            "kind": "diff", "patch": {"ref": "p", "digest": "d", "truncated": false}
        }))
        .is_err());
        assert!(serde_json::from_value::<ReferencePart>(json!({"kind": "diff"})).is_err());
        assert!(serde_json::from_value::<ReferenceHistoryEvent>(json!({
            "type": "referenceHistoryChanged",
            "target": {"hostId": "h", "ownerId": "o", "epoch": "1", "backendSessionId": "s"},
            "changeSeq": 1
        }))
        .is_err());
        assert!(
            serde_json::from_value::<ReferenceHistoryDeltaResponse>(json!({
                "mode": "reset",
                "reason": "stale",
                "page": {
                    "source": "scrollback",
                    "availability": "scrollback",
                    "turns": [],
                    "hasMore": false,
                    "generation": "g",
                    "unavailableReason": "x"
                }
            }))
            .is_err()
        );
        assert!(serde_json::from_value::<ReferenceSessionStartup>(json!({
            "kind": "agentContinue",
            "agentType": "claude",
            "providerSession": {"key": "session_id", "id": "n"},
            "mode": "copy"
        }))
        .is_err());
        assert!(serde_json::from_value::<ReferenceSessionStartup>(json!({
            "kind": "agentResume", "agentType": "claude", "mode": "resume"
        }))
        .is_err());
        assert!(serde_json::from_value::<ReferenceHistoryAnchor>(json!({
            "streamId": "s", "generation": "g", "anchorTurnId": "t"
        }))
        .is_err());
        assert!(
            serde_json::from_value::<ReferenceComposerCapabilities>(json!({
                "models": {"current": null, "choices": [], "apply": "guess"},
                "options": [],
                "slashCommands": [],
                "followUp": {"queue": false, "steer": false}
            }))
            .is_err()
        );
    }
}
