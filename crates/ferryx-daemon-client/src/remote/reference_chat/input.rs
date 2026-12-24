//! Ordered original-pane input: submit, Stop and the queue they share (plan task 7).
//!
//! Ported from devswha/herdr-web-ui @
//! 54e5a1f67090cb09552d182e7e30dd0ecc314918 (MIT, docs/chat/HERDR_LICENSE).
//! Upstream anchors, read at the pinned revision:
//!
//! | Upstream | What this module ports |
//! |---|---|
//! | src/lib/compose.ts (composerMessage, composerPayload, MAX_COMPOSER_CHARS) | the normative
//!   byte shaping: trim the composer's own trailing CR/LF, normalize CRLF and a lone CR to LF,
//!   convert the pane's LF to CR, wrap in the paste markers only when the pane's own
//!   bracketed-paste mode is on, and submit the Enter SEPARATELY |
//! | server/index.ts (serialize, paneQueues, submitText, lastTyped, SUBMIT_DELAY_MS,
//!   TYPED_SETTLE_MS, SUBMIT_DEADLINE_MS, authorizeSocket) | the per-pane serialized transaction,
//!   the typed-settle, the deadline, the reauthorization before mutation, and the gap between the
//!   text and its Enter |
//! | server/index.ts case submit / case keys | the request-level refusals that type nothing
//!   (read_only, attach_held, agent_blocked, submit_timeout) and the one that must not
//!   (!clients.has(client)) |
//! | src/components/PaneTerminal.tsx:1332-1339 (abortTurn) | Stop is Escape, never a killing
//!   signal; the explicit terminal's Ctrl-C stays a separate, deliberate action |
//!
//! Frozen contract: docs/chat/herdr-port-contract.md section 5 (submit / Stop) and section 6 (the
//! shape_reference_submit and stop_keys_for entry points). This module owns the ordered input
//! transaction and nothing else: it declares no shared type, registers no route and edits no
//! sibling lane.
//!
//! ## What this module is, and is not
//!
//! * It NEVER launches, replaces or signals a process. Every byte reaches the pane through
//!   [ReferenceInputWriter], which the route layer implements over the EXISTING
//!   [crate::remote::backend::RemoteSessionBackend::write_input] seam ([ReferenceSessionWriter] is
//!   that adapter). There is no provider RPC, no managed child and no signal() call anywhere in
//!   this file; even the explicit terminal's Ctrl-C is the BYTE a terminal sends, not a signal
//!   delivered to a process.
//! * It performs NO authorization policy of its own. Whether a caller may mutate at all is the
//!   route layer's decision, handed in as the authorize callback; this module only decides WHEN
//!   that question is asked, which is what makes a mid-flight revoke safe.
//! * It NEVER guesses an outcome. A write that was dispatched and could not be confirmed is
//!   [ReferenceInputOutcome::OutcomeUnknown]: the pending record is held and is never replayed. A
//!   refusal that typed nothing says so and leaves no record behind.
//!
//! ## The ordering rule
//!
//! Submit, Stop and prompt answers share one queue PER TARGET, so a Stop tapped right after Send
//! cannot land between the text and its Enter. The queue is keyed on the owning target
//! ([reference_draft_key]: host + owner + daemon incarnation + backend session), never on a visual
//! leaf id and never globally - two panes' input do not wait on each other.
//!
//! ## Accept-then-unknown, and why it is not a retry
//!
//! The delivery ladder ends at [DeliveryStage::Accepted] here: the writer took the bytes. That is
//! not the provider having consumed them, and for a source with no native reader it is where the
//! ladder stops. When a write was dispatched and its confirmation was lost - a writer error, a
//! transport loss, or a reauthorization that refuses AFTER the paste already went - the honest
//! answer is [ReferenceInputOutcome::OutcomeUnknown] carrying [REFERENCE_OUTCOME_UNKNOWN_CODE],
//! never a silent success and never an automatic replay.
//!
//! ## One integration need this lane does not own
//!
//! The contract section 3 widening - ScopeErrorCode::OperationOutcomeUnknown with an explicit
//! serde rename to OPERATION_OUTCOME_UNKNOWN - belongs to the owner of
//! crates/ferryx-foundation/src/scoped_contracts.rs (contract section 8), not to this file. Until it lands, the
//! unknown outcome is carried by this lane's own variant with the wire string
//! [REFERENCE_OUTCOME_UNKNOWN_CODE] that types.rs already ships (and reference_is_outcome_unknown
//! already recognises); once the variant exists it maps 1:1 onto
//! ScopeError { code: OperationOutcomeUnknown, retryable: false }. A refusal that typed nothing
//! carries a real, frozen [ScopeErrorCode] today.

/// How long a submit may wait behind earlier input before it types nothing
/// (index.ts SUBMIT_DEADLINE_MS).
pub const REFERENCE_SUBMIT_DEADLINE_MS: u64 = 45_000;
