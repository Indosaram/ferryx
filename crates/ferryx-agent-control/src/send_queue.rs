//! Durable idle and scheduled sends.
//!
//! A send that cannot be typed now (the pane is busy, a person holds a draft, it is scheduled for
//! later or for the session's next wake) waits here as a row of the companion store
//! (`remote::companion_state`, `pending_sends`), so it survives a daemon restart. The worker types
//! it exactly once through `delivery::deliver` - the per-pane `ReferenceInputQueue`, never a second
//! write path - on the event that makes it due: the pane's idle edge, a held draft dropping, the
//! session waking, or the one timer armed to the earliest scheduled row.
//!
//! Crash safety: a row becomes `Dispatching` durably BEFORE any byte goes out. A refusal that typed
//! nothing puts it back to `Queued`; a terminal refusal is `Failed`; an outcome that may have typed
//! is `Unknown` and is never sent again. A row still `Dispatching` when the worker starts may have
//! typed, so it is promoted to `Unknown`; a `Queued` row never typed and waits for its event again.
//!
//! An answered inbox question is mailed to its pane through the same rows, once per item
//! (`mail_key`), and only after the item's delivery channel was claimed for the idle mailbox. A
//! secret request never becomes a row.
//!
//! Every store method is blocking; async callers go through `ferryx_foundation::blocking::run_blocking`.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use futures_util::future::BoxFuture;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::sync::Notify;

use super::delivery::{self, DeliveryReport};
use super::events::{AgentEventBus, AgentObservation};
use super::inbox::{DeliveryChannel, InboxError, InboxItem, InboxKind, InboxStatus, InboxStore};
use super::outcome::{is_outcome_unknown_code, CanonicalDeliveryState, SentReceipt};
use super::{AgentControlState, ScheduledSendPayload, SendMode};
use ferryx_daemon_client::remote::machine_protocol::MutationFailedEvent;
use ferryx_foundation::scoped_contracts::{ScopeError, ScopeErrorCode};
use ferryx_remote_core::companion_state::{
    CompanionState, CompanionStateError, CompanionStateStore, PendingSendRecord,
};

/// Key prefix of a send-queue row in `pending_sends`.
const ROW_PREFIX: &str = "send-queue-v1:";
/// The `device_id` every send-queue row carries; journal-backed slots name a real device.
const ROW_DEVICE: &str = "send-queue";
/// The longest text a queued send may carry.
const TEXT_MAX_BYTES: usize = super::policy::AGENT_CONTROL_HTTP_BODY_MAX;
/// The longest question title an inbox mail quotes.
const MAIL_TITLE_MAX_CHARS: usize = 200;

/// The pane is gone; its queued sends fail.
pub const SESSION_EXITED: &str = "SESSION_EXITED";
/// The caller is no longer allowed to type into the pane.
pub const UNAUTHORIZED: &str = "UNAUTHORIZED";
/// The send can never be typed into this pane as it is.
pub const INVALID_TARGET: &str = "INVALID_TARGET";
/// The person withdrew a send whose outcome was unknown.
pub const CANCELLED: &str = "CANCELLED";
/// The `refusalCode` of a send typed into nothing because its record could not be written.
pub const RECORD_UNAVAILABLE: &str = "RECORD_UNAVAILABLE";

/// Why a row is waiting. None of these typed anything.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum QueueReason {
    AgentBusy,
    HumanDraftPresent,
    HumanDraftUnknown,
    ScheduledTime,
    AwaitingNextWake,
    OfflineOrThrottled,
    /// A question or an approval is open, which "Send now" never types over.
    PromptOpen,
    /// The pane reports another conversation than the one this row was bound to.
    ConversationChanged,
    /// No agent runs in the pane: the message waits for one instead of reaching a shell.
    NoAgent,
    /// The agent is still starting and accepts no input yet.
    AgentBooting,
    /// The pane's process is stopped and reads nothing.
    Suspended,
    /// The agent's screen has shown nothing Ferryx recognises as ready for input for
    /// [`delivery::UNRECOGNIZED_SCREEN_BOUND`]: the owner is told, and nothing is typed blind.
    ScreenUnrecognized,
    /// The daemon cannot write the record of what it would type, so it types nothing.
    RecordUnavailable,
}

impl QueueReason {
    /// The reason a [`CanonicalDeliveryState::Queued`] carries.
    pub fn wire(self) -> &'static str {
        match self {
            Self::AgentBusy => "AGENT_BUSY",
            Self::HumanDraftPresent => "HUMAN_DRAFT_PRESENT",
            Self::HumanDraftUnknown => "HUMAN_DRAFT_UNKNOWN",
            Self::ScheduledTime => "SCHEDULED_TIME",
            Self::AwaitingNextWake => "AWAITING_NEXT_WAKE",
            Self::OfflineOrThrottled => "OFFLINE_OR_THROTTLED",
            Self::PromptOpen => "PROMPT_OPEN",
            Self::ConversationChanged => "CONVERSATION_CHANGED",
            Self::NoAgent => "NO_AGENT",
            Self::AgentBooting => "AGENT_BOOTING",
            Self::Suspended => "PANE_SUSPENDED",
            Self::ScreenUnrecognized => delivery::SCREEN_UNRECOGNIZED,
            Self::RecordUnavailable => RECORD_UNAVAILABLE,
        }
    }

    /// The hold a typing-gate refusal names, from its `refusalCode`.
    fn of_gate_code(code: &str) -> Option<Self> {
        match code {
            delivery::AGENT_BUSY => Some(Self::AgentBusy),
            delivery::PROMPT_OPEN => Some(Self::PromptOpen),
            delivery::AGENT_BOOTING => Some(Self::AgentBooting),
            delivery::PANE_SUSPENDED => Some(Self::Suspended),
            delivery::NO_AGENT => Some(Self::NoAgent),
            delivery::SCREEN_UNRECOGNIZED => Some(Self::ScreenUnrecognized),
            _ => None,
        }
    }

    /// The hold the pane verdict imposes on a row.
    fn of_gate(refusal: &delivery::GateRefusal) -> Self {
        match refusal {
            delivery::GateRefusal::Busy => Self::AgentBusy,
            delivery::GateRefusal::PromptOpen(_) => Self::PromptOpen,
            delivery::GateRefusal::Booting => Self::AgentBooting,
            delivery::GateRefusal::Suspended => Self::Suspended,
            delivery::GateRefusal::Unrecognized => Self::ScreenUnrecognized,
            // A gone pane is failed by the next drain, which asks `alive` first.
            delivery::GateRefusal::Shell | delivery::GateRefusal::Exited => Self::NoAgent,
        }
    }

    /// The hold a draft-gate refusal (`RefusalCode::wire_code`) or an unrecordable send names.
    fn of_draft_refusal(code: &str) -> Option<Self> {
        match code {
            "HUMAN_DRAFT_PRESENT" => Some(Self::HumanDraftPresent),
            "HUMAN_DRAFT_UNKNOWN" => Some(Self::HumanDraftUnknown),
            RECORD_UNAVAILABLE => Some(Self::RecordUnavailable),
            _ => None,
        }
    }
}

/// What a row types: the person's own message, or the answer to an inbox question.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum SendKind {
    UserMessage,
    InboxMail { item_id: String, mail_key: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "status",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum SendStatus {
    Queued {
        reason: QueueReason,
    },
    /// Durably marked before the first byte. Still here at startup means it may have typed.
    Dispatching {
        started_at_ms: u64,
    },
    Sent {
        receipt: SentReceipt,
    },
    Failed {
        code: String,
        message: String,
    },
    /// Bytes may have reached the pane. Terminal: never requeued, never retried.
    Unknown {
        code: String,
        message: String,
    },
    Cancelled,
}

impl SendStatus {
    pub fn is_terminal(&self) -> bool {
        matches!(
            self,
            Self::Sent { .. } | Self::Failed { .. } | Self::Unknown { .. } | Self::Cancelled
        )
    }

    /// The state a client renders.
    pub fn canonical(&self) -> CanonicalDeliveryState {
        match self {
            Self::Queued { reason } => CanonicalDeliveryState::Queued {
                reason: reason.wire().into(),
            },
            Self::Dispatching { .. } => CanonicalDeliveryState::Queued {
                reason: "DISPATCHING".into(),
            },
            Self::Sent { receipt } => CanonicalDeliveryState::Sent {
                receipt: receipt.clone(),
            },
            Self::Failed { code, message } => {
                CanonicalDeliveryState::failed(code.clone(), message.clone())
            }
            Self::Unknown { code, message } => {
                CanonicalDeliveryState::unknown(code.clone(), message.clone())
            }
            Self::Cancelled => CanonicalDeliveryState::Failed {
                code: CANCELLED.into(),
                message: "the send was withdrawn".into(),
            },
        }
    }
}

/// One queued send. Carries the person's text, so it has no `Debug`.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct QueuedSend {
    pub request_id: String,
    pub session_id: String,
    pub kind: SendKind,
    pub text: String,
    pub mode: SendMode,
    pub status: SendStatus,
    pub created_at_ms: u64,
    pub deliver_after_ms: Option<u64>,
    /// The session wake (wall ms) at or before enqueue; a `NextWake` row is due on a later wake.
    pub next_wake_epoch: Option<u64>,
    pub attempts: u32,
    pub last_reason: Option<QueueReason>,
    /// When the interrupt of an `Interrupt` row was issued. It is issued at most once.
    pub interrupt_dispatched_at_ms: Option<u64>,
    /// The paired device that queued this send; `None` for the owner and for inbox mail. Kept
    /// only in the row's companion JSON, so the drain re-checks that device before it types.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub submitted_by_device_id: Option<String>,
    /// Optional conversation-identity precondition enforced both at submit and before
    /// interrupting/delivering from the queue.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_conversation_id: Option<String>,
    /// Staged file attachment ids kept with the row until it settles.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachment_ids: Vec<String>,
    /// The directories of those files on this machine, emptied once they are removed.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub staged_dirs: Vec<PathBuf>,
    /// Queued from a pane's chat: a paired device's needs the permission that typing in chat
    /// needs.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub chat: bool,
    /// "Send now" or a [`SendMode::Now`] send: typed without waiting for the pane to be idle,
    /// through the gates of a person's own send.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub immediate: bool,
    /// The sender asks whether this id arrived ([`ScheduledSendPayload::receipt`]).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub receipt: bool,
    /// The conversation was not known when this was queued and was bound to the first one the
    /// pane reported: while the pane reports another, the row is held instead of failed.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub late_bound: bool,
    /// The agent that held the pane when the row was written ([`AgentEventBus::agent_mark`]).
    /// An unbound row is never typed to another agent: its conversation started after the row.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_mark: Option<String>,
    /// The agent the sender named for the pane, for a pane whose agent this host cannot see.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub registry_id: Option<String>,
}

/// One pane-chat message to queue.
pub struct ChatSend {
    pub request_id: String,
    pub session_id: String,
    pub text: String,
    pub expected_conversation_id: Option<String>,
    /// The agent the sender named for the pane.
    pub registry_id: Option<String>,
    pub attachment_ids: Vec<String>,
    pub staged_dirs: Vec<PathBuf>,
    /// An earlier attempt may have typed it: it is held for the person and never sent by itself.
    pub unconfirmed: bool,
    /// The agent holding the pane as it was queued ([`AgentEventBus::agent_mark`]).
    pub agent_mark: Option<String>,
}

/// How long a row held on an unrecognised screen may still wait: until the screen has read as
/// nothing known for [`delivery::UNRECOGNIZED_SCREEN_BOUND`], or, when the bus keeps no time for
/// that screen, until the row has waited that long.
fn unrecognized_left(bus: &AgentEventBus, row: &QueuedSend, now: u64) -> Duration {
    delivery::unrecognized_due_in(bus, &row.session_id).unwrap_or_else(|| {
        delivery::UNRECOGNIZED_SCREEN_BOUND
            .saturating_sub(Duration::from_millis(now.saturating_sub(row.created_at_ms)))
    })
}

fn valid_text(text: &str) -> bool {
    !text.trim().is_empty() && !text.contains('\0') && text.len() <= TEXT_MAX_BYTES
}

fn valid_request_id(request_id: &str) -> bool {
    !request_id.trim().is_empty() && request_id.len() <= 200
}

/// How a send-now row ends that the agent could not take at once.
fn declined_now(reason: QueueReason) -> SendStatus {
    SendStatus::Failed {
        code: reason.wire().into(),
        message: format!(
            "the agent cannot take this message now ({}); nothing was typed",
            reason.wire()
        ),
    }
}

fn interrupted_dispatch() -> SendStatus {
    SendStatus::Unknown {
        code: ferryx_hub_proto::agent_control::OPERATION_OUTCOME_UNKNOWN.into(),
        message: "the send was being typed when it was interrupted; it may have reached the pane"
            .into(),
    }
}

fn unconfirmed_status() -> SendStatus {
    SendStatus::Unknown {
        code: ferryx_hub_proto::agent_control::OPERATION_OUTCOME_UNKNOWN.into(),
        message: "an earlier attempt may already have typed this message".into(),
    }
}

/// Whether the worker still has to look at this row: it waits, is being typed, holds the chat
/// rows behind it, or still keeps files on disk.
fn needs_drain(row: &QueuedSend) -> bool {
    match row.status {
        SendStatus::Queued { .. } | SendStatus::Dispatching { .. } => true,
        // An unknown outcome holds every row of its pane until the person resolves it.
        SendStatus::Unknown { .. } => true,
        SendStatus::Sent { .. } | SendStatus::Failed { .. } | SendStatus::Cancelled => {
            !row.staged_dirs.is_empty()
        }
    }
}

/// Whether a late-bound row waits for its conversation to come back to the pane.
/// Whether the conversation a row was meant for is gone: a late-bound row's pane reports another
/// conversation, or an unbound row's pane is held by an agent that arrived after it was queued
/// (its conversation started after the row, so the row was never meant for it).
fn conversation_changed(row: &QueuedSend, current: Option<&str>, agent: Option<&str>) -> bool {
    let rebound =
        row.late_bound && current.is_some() && row.expected_conversation_id.as_deref() != current;
    let new_agent = row.expected_conversation_id.is_none()
        && match (row.agent_mark.as_deref(), agent) {
            (Some(queued), Some(now)) => same_run(queued, now) && queued != now,
            _ => false,
        };
    rebound || new_agent
}

/// Whether two agent marks (`instance:arrival`) were counted by the same daemon run. Arrivals
/// of different runs cannot be compared: a row queued before a restart or handover is not held
/// for an agent that merely is the same one counted again.
fn same_run(queued: &str, now: &str) -> bool {
    queued.rsplit_once(':').map(|(run, _)| run) == now.rsplit_once(':').map(|(run, _)| run)
}

/// Whether a row that is no longer waiting on anything may lose its files.
fn abandoned(status: &SendStatus) -> bool {
    matches!(status, SendStatus::Failed { .. } | SendStatus::Cancelled)
}

/// The row to type next: the oldest queued one, except that a row held for another conversation
/// is passed over. A send whose outcome is unknown holds the pane's whole queue, whatever its
/// place and kind ("Send now" included), until the person resolves it: what is typed next could
/// otherwise land on top of it.
fn next_queued<'a>(
    rows: &'a [QueuedSend],
    current: Option<&str>,
    agent: Option<&str>,
) -> Option<&'a QueuedSend> {
    if rows
        .iter()
        .any(|row| matches!(row.status, SendStatus::Unknown { .. }))
    {
        return None;
    }
    rows.iter().find(|row| {
        matches!(row.status, SendStatus::Queued { .. })
            && !conversation_changed(row, current, agent)
    })
}

/// What one dispatch learned, already folded into what the row becomes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DispatchOutcome {
    /// The pane took the bytes.
    Delivered(SentReceipt),
    /// Nothing was typed; the row waits again.
    NotReady(QueueReason),
    /// Nothing was typed and nothing ever will be.
    Refused { code: String, message: String },
    /// Bytes may have been typed.
    Unknown { code: String, message: String },
}

#[derive(Debug, thiserror::Error)]
pub enum SendQueueError {
    #[error("INVALID_REQUEST")]
    InvalidRequest,
    #[error("REQUEST_CONFLICT")]
    RequestConflict,
    #[error("SECRET_MAIL_FORBIDDEN")]
    SecretMailForbidden,
    #[error(transparent)]
    Store(#[from] CompanionStateError),
    #[error(transparent)]
    Inbox(#[from] InboxError),
    #[error("SEND_QUEUE_WORKER_FAILED")]
    WorkerFailed,
}

fn digest(session_id: &str, text: &str, mode: &SendMode) -> String {
    let mut hasher = Sha256::new();
    hasher.update(session_id.as_bytes());
    hasher.update([0]);
    hasher.update(text.as_bytes());
    hasher.update([0]);
    hasher.update(serde_json::to_vec(mode).unwrap_or_default());
    format!("{:x}", hasher.finalize())
}

fn decode(row: &PendingSendRecord) -> Result<QueuedSend, CompanionStateError> {
    serde_json::from_str(&row.input).map_err(|_| CompanionStateError::Corrupt)
}

/// Writes `row` into its `pending_sends` slot. The outer fields follow the status so retention
/// and startup reconciliation read the row correctly: waiting rows are never pruned, terminal
/// rows are, and an unknown outcome is kept.
fn save(
    state: &mut CompanionState,
    row: &QueuedSend,
    now_ms: u64,
) -> Result<(), CompanionStateError> {
    let key = format!("{ROW_PREFIX}{}", row.request_id);
    let revision = state
        .pending_sends
        .get(&key)
        .map_or(1, |slot| slot.revision.saturating_add(1));
    let (awaiting_dispatch, dispatch_started_at_ms, completed_at_ms, outcome_unknown) =
        match &row.status {
            SendStatus::Queued { .. } => (true, None, None, false),
            SendStatus::Dispatching { started_at_ms } => (false, Some(*started_at_ms), None, false),
            SendStatus::Sent { .. } | SendStatus::Failed { .. } | SendStatus::Cancelled => {
                (false, Some(now_ms), Some(now_ms), false)
            }
            SendStatus::Unknown { .. } => (false, Some(now_ms), Some(now_ms), true),
        };
    state.pending_sends.insert(
        key,
        PendingSendRecord {
            device_id: ROW_DEVICE.into(),
            request_id: row.request_id.clone(),
            digest: digest(&row.session_id, &row.text, &row.mode),
            session_id: row.session_id.clone(),
            input: serde_json::to_string(row).map_err(|_| CompanionStateError::Corrupt)?,
            issued_at_ms: row.created_at_ms,
            awaiting_dispatch,
            dispatch_started_at_ms,
            completed_at_ms,
            outcome_unknown,
            revision,
        },
    );
    Ok(())
}

fn rows_of(state: &CompanionState) -> Result<Vec<QueuedSend>, CompanionStateError> {
    let mut rows = state
        .pending_sends
        .iter()
        .filter(|(key, _)| key.starts_with(ROW_PREFIX))
        .map(|(_, slot)| decode(slot))
        .collect::<std::result::Result<Vec<_>, _>>()?;
    rows.sort_by(|a, b| (a.created_at_ms, &a.request_id).cmp(&(b.created_at_ms, &b.request_id)));
    Ok(rows)
}

/// The inbox items the companion store holds (`agent_control::inbox` keeps each item's JSON in
/// its row's `answer` slot). A row that does not decode as an item is skipped.
pub fn inbox_items(state: &CompanionState) -> Vec<InboxItem> {
    state
        .inbox_items
        .values()
        .filter_map(|row| row.answer.as_deref())
        .filter_map(|json| serde_json::from_str(json).ok())
        .collect()
}

/// The fixed text an answered inbox question is mailed to its pane with.
pub fn mail_text(question: &str, item_id: &str, answer: &str) -> String {
    let title: String = question
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(MAIL_TITLE_MAX_CHARS)
        .collect();
    format!("The user answered your question \"{title}\" ({item_id}): {answer}")
}

/// The reason a fresh row waits before its first readiness check.
fn initial_reason(mode: SendMode, now_ms: u64) -> QueueReason {
    match mode {
        SendMode::AtMs(at) if at > now_ms => QueueReason::ScheduledTime,
        SendMode::NextWake => QueueReason::AwaitingNextWake,
        SendMode::AtMs(_) | SendMode::Interrupt | SendMode::AfterTurn | SendMode::Now => {
            QueueReason::AgentBusy
        }
    }
}

/// Outcome of queueing an automated usage-limit resume prompt through [`SendQueueStore`].
#[derive(Clone, PartialEq, Eq)]
pub enum AutoResumeEnqueueResult {
    /// Queued (or idempotently replayed under the same deterministic `request_id`).
    Enqueued(QueuedSend),
    /// Human or foreign input arrived in `session_id` after `paused_at_seq`; nothing was queued.
    CancelledByHumanInput {
        session_id: String,
        paused_at_seq: u64,
    },
}

/// The send queue over the companion store's `pending_sends`. Clone it freely.
#[derive(Clone)]
pub struct SendQueueStore {
    store: Arc<CompanionStateStore>,
}

impl SendQueueStore {
    pub fn new(store: Arc<CompanionStateStore>) -> Self {
        Self { store }
    }

    pub fn get(&self, request_id: &str) -> Result<Option<QueuedSend>, SendQueueError> {
        let state = self.store.snapshot()?;
        Ok(state
            .pending_sends
            .get(&format!("{ROW_PREFIX}{request_id}"))
            .map(decode)
            .transpose()?)
    }

    /// Every row, oldest first.
    pub fn rows(&self) -> Result<Vec<QueuedSend>, SendQueueError> {
        Ok(rows_of(&self.store.snapshot()?)?)
    }

    /// The answered questions of `session_id` whose answer is mail for the pane.
    pub fn mail_candidates(&self, session_id: &str) -> Result<Vec<String>, SendQueueError> {
        Ok(inbox_items(&self.store.snapshot()?)
            .into_iter()
            .filter(|item| {
                item.session_id == session_id
                    && matches!(item.kind, InboxKind::Question)
                    && item.status == InboxStatus::Answered
                    && item.delivery_channel == Some(DeliveryChannel::IdleMailbox)
            })
            .map(|item| item.item_id)
            .collect())
    }

    /// Queues an idempotent usage-limit auto-resume prompt only when the pane's
    /// [`crate::fence::HumanInputFence`] still holds (no human or foreign input arrived after
    /// `paused_at_seq`). Replaying the same deterministic `request_id` returns the existing row.
    pub fn enqueue_auto_resume(
        &self,
        bus: &AgentEventBus,
        fence: &crate::fence::HumanInputFence,
        request_id: String,
        text: String,
        wake_epoch: u64,
        now_ms: u64,
    ) -> Result<AutoResumeEnqueueResult, SendQueueError> {
        if fence.check(bus, &request_id).is_err() {
            return Ok(AutoResumeEnqueueResult::CancelledByHumanInput {
                session_id: fence.session_id.clone(),
                paused_at_seq: fence.paused_at_seq,
            });
        }
        let payload = ScheduledSendPayload {
            request_id,
            session_id: fence.session_id.clone(),
            text,
            mode: SendMode::AfterTurn,
            expected_conversation_id: None,
            receipt: false,
        };
        let row = self.enqueue(&payload, None, wake_epoch, now_ms)?;
        Ok(AutoResumeEnqueueResult::Enqueued(row))
    }

    /// Queues the person's message, sent by `submitted_by_device_id` (`None` for the owner). A
    /// request id seen before returns its row when it asked for the same send from the same
    /// sender, and is a conflict when it asked for another.
    pub fn enqueue(
        &self,
        payload: &ScheduledSendPayload,
        submitted_by_device_id: Option<String>,
        wake_epoch: u64,
        now_ms: u64,
    ) -> Result<QueuedSend, SendQueueError> {
        let ScheduledSendPayload {
            request_id,
            session_id,
            text,
            mode,
            expected_conversation_id,
            receipt,
        } = payload;
        if !valid_request_id(request_id) || session_id.trim().is_empty() || !valid_text(text) {
            return Err(SendQueueError::InvalidRequest);
        }
        let expected_conversation_id = match expected_conversation_id.as_deref() {
            Some(raw) => Some(
                super::validate_expected_conversation_id(raw)
                    .map_err(|_| SendQueueError::InvalidRequest)?
                    .to_string(),
            ),
            None => None,
        };
        let row = QueuedSend {
            request_id: request_id.clone(),
            session_id: session_id.clone(),
            kind: SendKind::UserMessage,
            text: text.clone(),
            mode: *mode,
            status: SendStatus::Queued {
                reason: initial_reason(*mode, now_ms),
            },
            created_at_ms: now_ms,
            deliver_after_ms: match mode {
                SendMode::AtMs(at) => Some(*at),
                SendMode::Interrupt | SendMode::AfterTurn | SendMode::Now | SendMode::NextWake => {
                    None
                }
            },
            next_wake_epoch: (*mode == SendMode::NextWake).then_some(wake_epoch),
            attempts: 0,
            last_reason: None,
            interrupt_dispatched_at_ms: None,
            submitted_by_device_id,
            expected_conversation_id,
            attachment_ids: Vec::new(),
            staged_dirs: Vec::new(),
            chat: false,
            immediate: *mode == SendMode::Now,
            receipt: *receipt,
            late_bound: false,
            agent_mark: None,
            registry_id: None,
        };
        let row = self.store.update(now_ms, |state| {
            if let Some(slot) = state
                .pending_sends
                .get(&format!("{ROW_PREFIX}{request_id}"))
            {
                let held = decode(slot)?;
                // A `Now` send its pane could not take typed nothing and was handed back to its
                // sender, who sends the same request again once the pane can take it.
                let declined =
                    held.mode == SendMode::Now && matches!(held.status, SendStatus::Failed { .. });
                if !declined {
                    let same_conversation = match (
                        held.expected_conversation_id.as_deref(),
                        row.expected_conversation_id.as_deref(),
                    ) {
                        (Some(a), Some(b)) => a == b,
                        // A send queued before the pane reported its conversation (or replayed
                        // without one) is still the same send once the conversation is known.
                        _ => true,
                    };
                    let same = held.session_id == row.session_id
                        && held.text == row.text
                        && held.mode == row.mode
                        && held.submitted_by_device_id == row.submitted_by_device_id
                        && same_conversation;
                    return Ok(same.then_some(held));
                }
            }
            save(state, &row, now_ms)?;
            Ok(Some(row))
        })?;
        row.ok_or(SendQueueError::RequestConflict)
    }

    /// Fails a [`SendMode::Now`] row its pane could not take at once, with the reason, instead
    /// of keeping it here: it typed nothing, and its sender keeps it as a message of its own. A
    /// `Now` row left waiting would be typed later into whatever the pane does then, a turn
    /// nobody follows. `None` when the row is not a waiting `Now` row.
    pub fn decline_now(
        &self,
        request_id: &str,
        now_ms: u64,
    ) -> Result<Option<QueuedSend>, SendQueueError> {
        let mut declined = false;
        let row = self.edit(request_id, now_ms, |row| {
            let reason = match &row.status {
                SendStatus::Queued { reason } if row.mode == SendMode::Now => *reason,
                _ => return false,
            };
            row.status = declined_now(reason);
            declined = true;
            true
        })?;
        Ok(row.filter(|_| declined))
    }

    /// Queues the answer of one inbox question for its pane, once.
    ///
    /// A secret request is refused before anything else: its answer never leaves the CLI. A
    /// question is queued only after its delivery channel is the idle mailbox, so a blocking caller
    /// that is still connected keeps its answer on stdout and the pane never gets it twice. `None`
    /// when the item is not (yet) mail for the pane.
    pub fn enqueue_inbox_mail(
        &self,
        inbox: &InboxStore,
        item_id: &str,
        now_ms: u64,
    ) -> Result<Option<QueuedSend>, SendQueueError> {
        let item = inbox.get(item_id)?;
        let InboxKind::Question = item.kind else {
            return Err(SendQueueError::SecretMailForbidden);
        };
        if item.status != InboxStatus::Answered
            || item.delivery_channel != Some(DeliveryChannel::IdleMailbox)
        {
            return Ok(None);
        }
        match inbox.claim_delivery_channel(item_id, DeliveryChannel::IdleMailbox) {
            Ok(_) => {}
            Err(InboxError::DeliveryChannelClaimed) => return Ok(None),
            Err(error) => return Err(error.into()),
        }
        let answer = item
            .answer_record
            .and_then(|record| record.answer)
            .ok_or(SendQueueError::InvalidRequest)?;
        let mail_key = item
            .mail_key
            .unwrap_or_else(|| format!("inbox-answer:{item_id}"));
        let row = QueuedSend {
            request_id: format!("inbox-mail:{item_id}"),
            session_id: item.session_id,
            kind: SendKind::InboxMail {
                item_id: item_id.into(),
                mail_key: mail_key.clone(),
            },
            text: mail_text(&item.question, item_id, &answer),
            mode: SendMode::AfterTurn,
            status: SendStatus::Queued {
                reason: QueueReason::AgentBusy,
            },
            created_at_ms: now_ms,
            deliver_after_ms: None,
            next_wake_epoch: None,
            attempts: 0,
            last_reason: None,
            interrupt_dispatched_at_ms: None,
            submitted_by_device_id: None,
            expected_conversation_id: None,
            attachment_ids: Vec::new(),
            staged_dirs: Vec::new(),
            chat: false,
            immediate: false,
            receipt: false,
            late_bound: false,
            agent_mark: None,
            registry_id: None,
        };
        let row = self.store.update(now_ms, |state| {
            let mailed = rows_of(state)?.into_iter().find(|held| {
                matches!(&held.kind, SendKind::InboxMail { mail_key: key, .. } if *key == mail_key)
            });
            if let Some(held) = mailed {
                return Ok(held);
            }
            save(state, &row, now_ms)?;
            Ok(row)
        })?;
        Ok(Some(row))
    }

    /// Applies `edit` to one row and returns it, or `None` when there is no such row.
    fn edit(
        &self,
        request_id: &str,
        now_ms: u64,
        edit: impl FnOnce(&mut QueuedSend) -> bool,
    ) -> Result<Option<QueuedSend>, SendQueueError> {
        Ok(self.store.update(now_ms, |state| {
            let Some(slot) = state
                .pending_sends
                .get(&format!("{ROW_PREFIX}{request_id}"))
            else {
                return Ok(None);
            };
            let mut row = decode(slot)?;
            if edit(&mut row) {
                save(state, &row, now_ms)?;
            }
            Ok(Some(row))
        })?)
    }

    /// Records why a queued row still waits. A row that left `Queued` is not touched.
    pub fn hold(
        &self,
        request_id: &str,
        reason: QueueReason,
        now_ms: u64,
    ) -> Result<Option<QueuedSend>, SendQueueError> {
        self.edit(request_id, now_ms, |row| match row.status {
            SendStatus::Queued { reason: held } if held != reason => {
                row.status = SendStatus::Queued { reason };
                row.last_reason = Some(reason);
                true
            }
            _ => false,
        })
    }

    /// Records, before the interrupt goes out, that this row's interrupt was issued. `false` when
    /// it already was: the interrupt is never issued twice.
    pub fn mark_interrupt(&self, request_id: &str, now_ms: u64) -> Result<bool, SendQueueError> {
        let mut marked = false;
        self.edit(request_id, now_ms, |row| {
            if row.interrupt_dispatched_at_ms.is_some()
                || !matches!(row.status, SendStatus::Queued { .. })
            {
                return false;
            }
            row.interrupt_dispatched_at_ms = Some(now_ms);
            marked = true;
            true
        })?;
        Ok(marked)
    }

    /// `Queued -> Dispatching`, durably. `None` when the row is not queued: another drain took it
    /// or it already ended. The caller types only after this returns the row.
    pub fn begin_dispatch(
        &self,
        request_id: &str,
        now_ms: u64,
    ) -> Result<Option<QueuedSend>, SendQueueError> {
        let mut began = false;
        let row = self.edit(request_id, now_ms, |row| {
            if !matches!(row.status, SendStatus::Queued { .. }) {
                return false;
            }
            row.status = SendStatus::Dispatching {
                started_at_ms: now_ms,
            };
            row.attempts = row.attempts.saturating_add(1);
            began = true;
            true
        })?;
        Ok(row.filter(|_| began))
    }

    /// Folds a dispatch outcome into a `Dispatching` row. Any other row is returned unchanged.
    pub fn finish(
        &self,
        request_id: &str,
        outcome: DispatchOutcome,
        now_ms: u64,
    ) -> Result<Option<QueuedSend>, SendQueueError> {
        self.edit(request_id, now_ms, |row| {
            if !matches!(row.status, SendStatus::Dispatching { .. }) {
                return false;
            }
            row.status = match outcome {
                DispatchOutcome::Delivered(receipt) => SendStatus::Sent { receipt },
                // It never waits: left queued, another drain could type it after the refusal.
                DispatchOutcome::NotReady(reason) if row.mode == SendMode::Now => {
                    declined_now(reason)
                }
                DispatchOutcome::NotReady(reason) => {
                    row.last_reason = Some(reason);
                    SendStatus::Queued { reason }
                }
                DispatchOutcome::Refused { code, message } => SendStatus::Failed { code, message },
                DispatchOutcome::Unknown { code, message } => SendStatus::Unknown { code, message },
            };
            true
        })
    }

    /// Settles every unsettled row of a pane that is gone: a waiting row fails, and a row that
    /// was being typed when the pane went becomes unknown (its bytes may have gone out). Returns
    /// the rows it failed.
    pub fn fail_session(
        &self,
        session_id: &str,
        now_ms: u64,
    ) -> Result<Vec<QueuedSend>, SendQueueError> {
        Ok(self.store.update(now_ms, |state| {
            let mut failed = Vec::new();
            for mut row in rows_of(state)? {
                if row.session_id != session_id {
                    continue;
                }
                match row.status {
                    SendStatus::Queued { .. } => {
                        row.status = SendStatus::Failed {
                            code: SESSION_EXITED.into(),
                            message: "the pane exited before the send was typed".into(),
                        };
                        save(state, &row, now_ms)?;
                        failed.push(row);
                    }
                    SendStatus::Dispatching { .. } => {
                        row.status = interrupted_dispatch();
                        save(state, &row, now_ms)?;
                    }
                    _ => {}
                }
            }
            Ok(failed)
        })?)
    }

    /// A row left `Dispatching` by a dispatch that never finished (its task was dropped): its
    /// bytes may have gone out, so it becomes unknown. Any other row is left alone.
    pub fn abandon_dispatch(
        &self,
        request_id: &str,
        now_ms: u64,
    ) -> Result<Option<QueuedSend>, SendQueueError> {
        self.edit(request_id, now_ms, |row| {
            if !matches!(row.status, SendStatus::Dispatching { .. }) {
                return false;
            }
            row.status = interrupted_dispatch();
            true
        })
    }

    /// Resolves a send held with an unknown outcome: the person decided it. Types nothing.
    pub fn resolve_unknown(
        &self,
        request_id: &str,
        now_ms: u64,
    ) -> Result<Option<QueuedSend>, SendQueueError> {
        self.edit(request_id, now_ms, |row| {
            if !matches!(row.status, SendStatus::Unknown { .. }) {
                return false;
            }
            row.status = SendStatus::Cancelled;
            true
        })
    }

    /// Queues one pane-chat message after every row the pane already holds. A request id this
    /// pane already queued with the same text returns that row unchanged, whatever became of it,
    /// so a caller that lost the answer can ask again without queueing the message twice. The
    /// same id with other text, or for another pane, is a conflict.
    pub fn enqueue_chat(
        &self,
        send: ChatSend,
        submitted_by_device_id: Option<String>,
        now_ms: u64,
    ) -> Result<QueuedSend, SendQueueError> {
        if !valid_request_id(&send.request_id)
            || send.session_id.trim().is_empty()
            || !valid_text(&send.text)
        {
            return Err(SendQueueError::InvalidRequest);
        }
        let expected_conversation_id = match send.expected_conversation_id.as_deref() {
            Some(raw) => Some(
                super::validate_expected_conversation_id(raw)
                    .map_err(|_| SendQueueError::InvalidRequest)?
                    .to_string(),
            ),
            None => None,
        };
        let mut row = QueuedSend {
            request_id: send.request_id,
            session_id: send.session_id,
            kind: SendKind::UserMessage,
            text: send.text,
            mode: SendMode::AfterTurn,
            status: if send.unconfirmed {
                unconfirmed_status()
            } else {
                SendStatus::Queued {
                    reason: QueueReason::AgentBusy,
                }
            },
            created_at_ms: now_ms,
            deliver_after_ms: None,
            next_wake_epoch: None,
            attempts: 0,
            last_reason: None,
            interrupt_dispatched_at_ms: None,
            submitted_by_device_id,
            expected_conversation_id,
            attachment_ids: send.attachment_ids,
            staged_dirs: send.staged_dirs,
            chat: true,
            immediate: false,
            receipt: false,
            late_bound: false,
            agent_mark: send.agent_mark,
            registry_id: send.registry_id,
        };
        let queued = self.store.update(now_ms, |state| {
            if let Some(slot) = state
                .pending_sends
                .get(&format!("{ROW_PREFIX}{}", row.request_id))
            {
                let held = decode(slot)?;
                return Ok(
                    (held.session_id == row.session_id && held.text == row.text).then_some(held)
                );
            }
            // Strictly after the newest row, so messages queued within one millisecond keep
            // their order.
            if let Some(newest) = rows_of(state)?
                .iter()
                .filter(|held| held.session_id == row.session_id)
                .map(|held| held.created_at_ms)
                .max()
            {
                row.created_at_ms = row.created_at_ms.max(newest.saturating_add(1));
            }
            save(state, &row, now_ms)?;
            Ok(Some(row.clone()))
        })?;
        queued.ok_or(SendQueueError::RequestConflict)
    }

    /// Applies `edit` to one row of `session_id`. `None` when the pane has no such row or
    /// `edit` refused it.
    fn change(
        &self,
        session_id: &str,
        request_id: &str,
        now_ms: u64,
        edit: impl FnOnce(&mut QueuedSend) -> bool,
    ) -> Result<Option<QueuedSend>, SendQueueError> {
        let mut changed = false;
        let row = self.edit(request_id, now_ms, |row| {
            changed = row.session_id == session_id && edit(row);
            changed
        })?;
        Ok(row.filter(|_| changed))
    }

    /// Replaces the text of a `Queued` row, keeping the files it already holds and adding the
    /// newly mentioned ones.
    pub fn edit_text(
        &self,
        session_id: &str,
        request_id: &str,
        text: &str,
        added: Vec<(String, PathBuf)>,
        now_ms: u64,
    ) -> Result<Option<QueuedSend>, SendQueueError> {
        if !valid_text(text) {
            return Err(SendQueueError::InvalidRequest);
        }
        self.change(session_id, request_id, now_ms, |row| {
            if !matches!(row.status, SendStatus::Queued { .. }) {
                return false;
            }
            row.text = text.to_string();
            for (id, dir) in added {
                row.attachment_ids.push(id);
                row.staged_dirs.push(dir);
            }
            true
        })
    }

    /// Withdraws a row the person can still decide on: waiting, unconfirmed or failed.
    pub fn cancel(
        &self,
        session_id: &str,
        request_id: &str,
        now_ms: u64,
    ) -> Result<Option<QueuedSend>, SendQueueError> {
        self.change(session_id, request_id, now_ms, |row| {
            if !matches!(
                row.status,
                SendStatus::Queued { .. } | SendStatus::Unknown { .. } | SendStatus::Failed { .. }
            ) {
                return false;
            }
            row.status = SendStatus::Cancelled;
            true
        })
    }

    /// Moves a `Queued` row to the front of its pane and lets it be typed while the pane is
    /// busy, as sending from the composer would. It never passes a send whose outcome is unknown:
    /// that row still holds the whole queue (see [`next_queued`]).
    pub fn send_now(
        &self,
        session_id: &str,
        request_id: &str,
        now_ms: u64,
    ) -> Result<Option<QueuedSend>, SendQueueError> {
        let front = self
            .rows()?
            .iter()
            .filter(|row| row.session_id == session_id)
            .map(|row| row.created_at_ms)
            .min()
            .unwrap_or(now_ms)
            .saturating_sub(1);
        self.change(session_id, request_id, now_ms, |row| {
            if !matches!(row.status, SendStatus::Queued { .. }) {
                return false;
            }
            row.mode = SendMode::AfterTurn;
            row.deliver_after_ms = None;
            row.next_wake_epoch = None;
            row.created_at_ms = front;
            row.immediate = true;
            true
        })
    }

    /// The person's retry of an unconfirmed row: the same message, in the same place and for the
    /// same conversation, under `new_request_id`. One store write, so the message is never lost
    /// or doubled between the two.
    pub fn retry_unknown(
        &self,
        session_id: &str,
        request_id: &str,
        new_request_id: &str,
        now_ms: u64,
    ) -> Result<Option<QueuedSend>, SendQueueError> {
        if !valid_request_id(new_request_id) {
            return Err(SendQueueError::InvalidRequest);
        }
        Ok(self.store.update(now_ms, |state| {
            if state
                .pending_sends
                .contains_key(&format!("{ROW_PREFIX}{new_request_id}"))
            {
                return Ok(None);
            }
            let Some(slot) = state
                .pending_sends
                .get(&format!("{ROW_PREFIX}{request_id}"))
            else {
                return Ok(None);
            };
            let mut old = decode(slot)?;
            if old.session_id != session_id || !matches!(old.status, SendStatus::Unknown { .. }) {
                return Ok(None);
            }
            let mut row = old.clone();
            row.request_id = new_request_id.to_string();
            row.status = SendStatus::Queued {
                reason: QueueReason::AgentBusy,
            };
            // The conversation it was meant for stays: a retry never re-binds it to whatever the
            // pane shows now.
            row.last_reason = None;
            row.attempts = 0;
            // A retried "Send now" waits for idle like a new message; a `Now` send stays one.
            row.immediate = row.mode == SendMode::Now;
            // The new row owns the files now.
            old.status = SendStatus::Cancelled;
            old.staged_dirs = Vec::new();
            save(state, &old, now_ms)?;
            save(state, &row, now_ms)?;
            Ok(Some(row))
        })?)
    }

    /// Removes the files of a row and forgets them. A file another unsettled row still lists is
    /// left to that row. A directory that cannot be removed stays on the row for the next drain.
    pub fn release_files(&self, request_id: &str, now_ms: u64) -> Result<(), SendQueueError> {
        let rows = self.rows()?;
        let Some(row) = rows.iter().find(|row| row.request_id == request_id) else {
            return Ok(());
        };
        let mut kept = Vec::new();
        for dir in &row.staged_dirs {
            let shared = rows.iter().any(|other| {
                other.request_id != request_id
                    && !abandoned(&other.status)
                    && other.staged_dirs.contains(dir)
            });
            if shared {
                continue;
            }
            match std::fs::remove_dir_all(dir) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    tracing::warn!(dir = %dir.display(), %error, "a settled send's file stays");
                    kept.push(dir.clone());
                }
            }
        }
        self.edit(request_id, now_ms, |row| {
            row.staged_dirs = kept;
            true
        })?;
        Ok(())
    }

    /// The staged directories some row that may still be typed lists.
    pub fn dirs_in_use(&self) -> Result<HashSet<PathBuf>, SendQueueError> {
        Ok(self
            .rows()?
            .into_iter()
            .filter(|row| !abandoned(&row.status))
            .flat_map(|row| row.staged_dirs)
            .collect())
    }

    /// Binds the pane's waiting chat rows that name no conversation to the one it reports.
    pub fn bind_conversation(
        &self,
        session_id: &str,
        conversation: &str,
        agent: Option<&str>,
        now_ms: u64,
    ) -> Result<(), SendQueueError> {
        Ok(self.store.update(now_ms, |state| {
            for mut row in rows_of(state)? {
                // A row queued under another agent is not this conversation's to take.
                let same_agent = row.agent_mark.is_none() || row.agent_mark.as_deref() == agent;
                if row.session_id == session_id
                    && row.chat
                    && row.expected_conversation_id.is_none()
                    && same_agent
                    && matches!(row.status, SendStatus::Queued { .. })
                {
                    row.expected_conversation_id = Some(conversation.to_string());
                    row.late_bound = true;
                    save(state, &row, now_ms)?;
                }
            }
            Ok(())
        })?)
    }

    /// Startup recovery. A `Dispatching` row may have typed: it becomes `Unknown` and is never sent
    /// again. A `Queued` row never typed (journal reconciliation may have flagged its slot; its
    /// own status is the authority) and waits for its event with a fresh authorization.
    pub fn recover(&self, now_ms: u64) -> Result<Vec<QueuedSend>, SendQueueError> {
        Ok(self.store.update(now_ms, |state| {
            let mut promoted = Vec::new();
            for mut row in rows_of(state)? {
                match row.status {
                    SendStatus::Dispatching { .. } => {
                        row.status = SendStatus::Unknown {
                            code: ferryx_hub_proto::agent_control::OPERATION_OUTCOME_UNKNOWN.into(),
                            message: "the daemon stopped while this send was being typed".into(),
                        };
                        save(state, &row, now_ms)?;
                        promoted.push(row);
                    }
                    SendStatus::Queued { .. } => {
                        let key = format!("{ROW_PREFIX}{}", row.request_id);
                        if state
                            .pending_sends
                            .get(&key)
                            .is_some_and(|slot| !slot.awaiting_dispatch || slot.outcome_unknown)
                        {
                            save(state, &row, now_ms)?;
                        }
                    }
                    SendStatus::Sent { .. }
                    | SendStatus::Failed { .. }
                    | SendStatus::Unknown { .. }
                    | SendStatus::Cancelled => {}
                }
            }
            Ok(promoted)
        })?)
    }
}

/// Folds what `delivery::deliver` answered into what the row becomes.
///
/// Only a refusal that proves nothing was typed puts the row back; an outcome that may have typed
/// is `Unknown`, whatever else it says.
pub fn classify_delivery(
    request_id: &str,
    session_id: &str,
    result: std::result::Result<DeliveryReport, ScopeError>,
) -> DispatchOutcome {
    match result {
        Ok(DeliveryReport::Started { run_id, .. }) => DispatchOutcome::Delivered(SentReceipt {
            request_id: request_id.into(),
            session_id: Some(session_id.into()),
            run_id: Some(run_id),
        }),
        // The writer took the bytes; only the start was not attributed. Typed, so never resent.
        Ok(DeliveryReport::Accepted { .. }) => DispatchOutcome::Delivered(SentReceipt {
            request_id: request_id.into(),
            session_id: Some(session_id.into()),
            run_id: None,
        }),
        Ok(DeliveryReport::NotReady { .. }) => DispatchOutcome::NotReady(QueueReason::AgentBusy),
        Err(error) => classify_refusal(&error),
    }
}

fn classify_refusal(error: &ScopeError) -> DispatchOutcome {
    let wire = serde_json::to_value(error.code)
        .ok()
        .and_then(|value| value.as_str().map(str::to_string))
        .unwrap_or_default();
    if error.code == ScopeErrorCode::OperationOutcomeUnknown || is_outcome_unknown_code(&wire) {
        return DispatchOutcome::Unknown {
            code: wire,
            message: error.message.clone(),
        };
    }
    let refused = |code: &str| DispatchOutcome::Refused {
        code: code.into(),
        message: error.message.clone(),
    };
    let gate = delivery::GateRefusal::of_error(error);
    if let Some(reason) = gate.and_then(QueueReason::of_gate_code) {
        return DispatchOutcome::NotReady(reason);
    }
    match error.code {
        ScopeErrorCode::ControlConflict => DispatchOutcome::NotReady(
            error
                .details
                .get("refusalCode")
                .and_then(serde_json::Value::as_str)
                .and_then(QueueReason::of_draft_refusal)
                .unwrap_or(QueueReason::AgentBusy),
        ),
        ScopeErrorCode::Timeout | ScopeErrorCode::InventoryIncomplete => {
            DispatchOutcome::NotReady(QueueReason::OfflineOrThrottled)
        }
        ScopeErrorCode::NotFound | ScopeErrorCode::TargetExpired => refused(SESSION_EXITED),
        ScopeErrorCode::Unauthorized | ScopeErrorCode::Forbidden => refused(UNAUTHORIZED),
        ScopeErrorCode::InvalidRequest
        | ScopeErrorCode::PayloadTooLarge
        | ScopeErrorCode::Unsupported
        | ScopeErrorCode::CaptureUnsupported
        | ScopeErrorCode::ProviderOwned
        | ScopeErrorCode::RequestConflict => refused(INVALID_TARGET),
        ScopeErrorCode::OperationOutcomeUnknown => DispatchOutcome::Unknown {
            code: wire,
            message: error.message.clone(),
        },
    }
}

/// The daemon side the worker drives. The production one types through `delivery::deliver`.
pub trait SendDispatcher: Send + Sync {
    /// Types the row once. Called only after the row is durably `Dispatching`.
    fn deliver(&self, row: QueuedSend) -> BoxFuture<'static, DispatchOutcome>;
    /// The provider's interrupt key (the `Stop` op). Issued at most once per interrupt row.
    fn interrupt(
        &self,
        session_id: String,
        request_id: String,
    ) -> BoxFuture<'static, std::result::Result<(), String>>;
    /// The hold a person's draft in the pane imposes, if any.
    fn draft_hold(&self, session_id: &str) -> Option<QueueReason>;
    /// Whether the pane still exists.
    fn alive(&self, session_id: String) -> BoxFuture<'static, bool>;
    /// Who holds the pane now, for the pane verdict. `named_registry` is the agent the sender
    /// named for it.
    fn occupant(&self, session_id: &str, named_registry: Option<&str>) -> delivery::PaneOccupant;
    /// A queued send that the host accepted and then failed for good; clients roll it back.
    fn mutation_failed(&self, event: MutationFailedEvent);
    /// Optional fallback lookup for the session's active `provider_session_id` when the
    /// `AgentEventBus` has not yet recorded one.
    fn provider_session_id(&self, _session_id: &str) -> Option<String> {
        None
    }
    /// Re-derives a pane that read busy for [`delivery::REDERIVE_BOUND`] from its own evidence
    /// (its agent's transcript shows the newest turn over with nothing typed after it, no prompt
    /// is open, the agent process holds the pane). On `Ready` it has already told the bus
    /// ([`crate::events::AgentEventBus::settle_input`], `note_turn_over`).
    fn rederive_busy(&self, _session_id: String) -> BoxFuture<'static, delivery::Rederived> {
        Box::pin(async { delivery::Rederived::Held })
    }
    /// Whether the pane's agent transcript shows a turn still open (something typed or a
    /// background notice after its newest final text). Asked right before waiting text is typed
    /// into a pane that reads ready: a duplicated or adopted idle reading is not believed over
    /// it. `false` when the transcript says nothing either way.
    fn turn_open(&self, _session_id: String) -> BoxFuture<'static, bool> {
        Box::pin(async { false })
    }
}

#[derive(Default)]
struct WorkerState {
    /// Sessions to look at on the next drain.
    dirty: HashSet<String>,
    /// Sessions that reached an idle edge: their answered inbox mail is picked up.
    mail_scan: HashSet<String>,
    /// Sessions with a queued row, as of the last drain.
    pending: HashSet<String>,
    /// The newest wake (wall ms) of each session.
    wakes: HashMap<String, u64>,
    /// The last observed state of each session, to see edges.
    last_state: HashMap<String, AgentControlState>,
    /// Sessions whose last reading showed a question or an approval.
    prompted: HashSet<String>,
    /// The last conversation each session reported.
    conversations: HashMap<String, String>,
    /// When each session's busy hold was last re-derived from its evidence: once per bound.
    rederived: HashMap<String, tokio::time::Instant>,
    /// When a row first found its agent ready (booted, idle) while it had not yet named the
    /// conversation the row expects (worker clock, ms): the identity wait counts from there.
    identity_since: HashMap<String, u64>,
    /// Per-session drain step, so one pane never has two rows in flight.
    steps: HashMap<String, Arc<tokio::sync::Mutex<()>>>,
    /// Cached earliest scheduled `AtMs` deadline (epoch ms) from the last queue snapshot.
    next_timer_ms: Option<u64>,
    /// Whether `next_timer_ms` must be refreshed from disk before arming the sleep timer.
    timer_dirty: bool,
}

/// The event-driven drain of one daemon's send queue.
pub struct SendQueueWorker {
    queue: SendQueueStore,
    inbox: Option<InboxStore>,
    bus: Arc<AgentEventBus>,
    dispatcher: Arc<dyn SendDispatcher>,
    clock: Arc<dyn Fn() -> u64 + Send + Sync>,
    wake: Notify,
    state: Mutex<WorkerState>,
    #[cfg(test)]
    rows_reads: std::sync::atomic::AtomicUsize,
}

/// When a row should be looked at again, if a timer is what makes it due.
/// How long after the quiet time a booting row is judged again, so the screen's quiet time has
/// passed by the bus's own clock too.
const BOOT_QUIET_MARGIN: Duration = Duration::from_millis(250);

fn timer_of(row: &QueuedSend, now_ms: u64) -> Option<u64> {
    match (row.mode, &row.status) {
        (SendMode::AtMs(at), SendStatus::Queued { .. }) if at > now_ms => Some(at),
        _ => None,
    }
}

impl SendQueueWorker {
    pub fn new(
        queue: SendQueueStore,
        inbox: Option<InboxStore>,
        bus: Arc<AgentEventBus>,
        dispatcher: Arc<dyn SendDispatcher>,
        clock: Arc<dyn Fn() -> u64 + Send + Sync>,
    ) -> Arc<Self> {
        Arc::new(Self {
            queue,
            inbox,
            bus,
            dispatcher,
            clock,
            wake: Notify::new(),
            state: Mutex::new(WorkerState {
                timer_dirty: true,
                ..WorkerState::default()
            }),
            #[cfg(test)]
            rows_reads: std::sync::atomic::AtomicUsize::new(0),
        })
    }

    pub fn store(&self) -> &SendQueueStore {
        &self.queue
    }

    fn now(&self) -> u64 {
        (self.clock)()
    }

    /// How long `row` may still wait for its ready agent to name the conversation it expects.
    /// `start` begins the wait when the row first finds the agent ready.
    fn identity_due_in(&self, row: &QueuedSend, now: u64, start: bool) -> Duration {
        let mut state = self.state.lock();
        let since = if start {
            Some(
                *state
                    .identity_since
                    .entry(row.request_id.clone())
                    .or_insert(now),
            )
        } else {
            state.identity_since.get(&row.request_id).copied()
        };
        // Not yet ready: the start's own hold and timers wake the row.
        let Some(since) = since else {
            return delivery::REDERIVE_BOUND;
        };
        delivery::REDERIVE_BOUND.saturating_sub(Duration::from_millis(now.saturating_sub(since)))
    }

    /// How long until `session_id`'s busy hold is re-derived: the bound, and at most once per
    /// bound, so evidence that showed a turn running is asked again only a bound later.
    fn rederive_due_in(&self, session_id: &str) -> Option<Duration> {
        let due = delivery::rederive_due_in(&self.bus, session_id)?;
        let last = self.state.lock().rederived.get(session_id).copied();
        let again = last.map_or(Duration::ZERO, |at| {
            delivery::REDERIVE_BOUND.saturating_sub(at.elapsed())
        });
        Some(due.max(again))
    }

    /// Looks at `session_id` on the next drain.
    pub fn poke(&self, session_id: &str) {
        self.state.lock().dirty.insert(session_id.to_string());
        self.wake.notify_one();
    }

    /// The pane's held draft changed; dropping it may make a held row due.
    pub fn note_draft_edge(&self, session_id: &str, held: bool) {
        if !held {
            self.poke(session_id);
        }
    }

    /// The session woke (a new run, a resume, a quota resume): `NextWake` rows queued before
    /// now become due.
    pub fn note_wake(&self, session_id: &str) {
        let now = self.now();
        self.state.lock().wakes.insert(session_id.to_string(), now);
        self.poke(session_id);
    }

    /// The pane is gone; on the next drain its queued rows fail and every row's files go.
    pub fn session_exited(&self, session_id: &str) {
        self.poke(session_id);
    }

    /// Looks at every pane with a row left, after exit notices were missed.
    pub fn poke_pending(&self) {
        {
            let mut state = self.state.lock();
            let pending: Vec<String> = state.pending.iter().cloned().collect();
            state.dirty.extend(pending);
        }
        self.wake.notify_one();
    }

    /// The wake epoch a `NextWake` row enqueued now waits past.
    pub fn wake_epoch(&self, session_id: &str) -> u64 {
        self.state
            .lock()
            .wakes
            .get(session_id)
            .copied()
            .unwrap_or(0)
            .max(self.now())
    }

    /// Folds one observer reading into the edges the queue drains on.
    fn observe(&self, observation: &AgentObservation) {
        let now = self.now();
        let session = observation.session_id.clone();
        let conversation = self.bus.provider_session_id(&session);
        let mut state = self.state.lock();
        let previous = state.last_state.insert(session.clone(), observation.state);
        // A pane read for the first time, or back from unknown, woke.
        if observation.state != AgentControlState::Unknown
            && matches!(previous, None | Some(AgentControlState::Unknown))
        {
            state.wakes.insert(session.clone(), now);
            state.dirty.insert(session.clone());
        }
        // A working report of a turn its transcript showed over counts as idle here too.
        let idle = delivery::reads_idle(&self.bus, &observation);
        if idle
            && (previous != Some(AgentControlState::Idle)
                || self.bus.turn_over_covers(&observation))
        {
            state.mail_scan.insert(session.clone());
            state.dirty.insert(session.clone());
        }
        // A prompt that closed lets a "Send now" row go; a new conversation binds or holds rows.
        let answered =
            if observation.state == AgentControlState::Blocked || observation.prompt_id.is_some() {
                state.prompted.insert(session.clone());
                false
            } else {
                state.prompted.remove(&session)
            };
        let moved = conversation.is_some_and(|current| {
            state.conversations.insert(session.clone(), current.clone()) != Some(current)
        });
        if (answered || moved) && state.pending.contains(&session) {
            state.dirty.insert(session.clone());
        }
        // Any idle reading may be the one that covers the pane's newest input; an unknown one
        // may be an exit. Only a pane with queued rows is drained for them.
        if state.pending.contains(&session) {
            state.timer_dirty = true;
            if idle || observation.state == AgentControlState::Unknown {
                state.dirty.insert(session);
            }
        }
    }

    fn step(&self, session_id: &str) -> Arc<tokio::sync::Mutex<()>> {
        Arc::clone(
            self.state
                .lock()
                .steps
                .entry(session_id.to_string())
                .or_default(),
        )
    }

    async fn blocking<T: Send + 'static>(
        &self,
        work: impl FnOnce(SendQueueStore) -> std::result::Result<T, SendQueueError> + Send + 'static,
    ) -> std::result::Result<T, SendQueueError> {
        let queue = self.queue.clone();
        ferryx_foundation::blocking::run_blocking(move || Ok(work(queue)))
            .await
            .map_err(|_| SendQueueError::WorkerFailed)?
    }

    async fn read_rows(&self) -> std::result::Result<Vec<QueuedSend>, SendQueueError> {
        #[cfg(test)]
        self.rows_reads
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.blocking(|queue| queue.rows()).await
    }

    fn update_cached_from_rows(&self, rows: &[QueuedSend]) {
        let now = self.now();
        let pending = rows
            .iter()
            .filter(|row| needs_drain(row))
            .map(|row| row.session_id.clone())
            .collect();
        let after_to_ms =
            |d: Duration| now.saturating_add(u64::try_from(d.as_millis()).unwrap_or(u64::MAX));
        let scheduled = rows.iter().filter_map(|row| timer_of(row, now)).min();
        let boot_window_ms =
            i64::try_from((delivery::UNVERIFIED_BOOT_QUIET + BOOT_QUIET_MARGIN).as_millis())
                .unwrap_or(i64::MAX);
        let bus_now = self.bus.lease_deadline(0);
        let booting = rows
            .iter()
            .filter(|row| {
                row.status
                    == SendStatus::Queued {
                        reason: QueueReason::AgentBooting,
                    }
            })
            .filter_map(|row| {
                let noted = self.bus.unreported_agent_noted_ms(&row.session_id)?;
                let reading = self.bus.latest(&row.session_id)?;
                if reading.state != AgentControlState::Idle || reading.prompt_id.is_some() {
                    return None;
                }
                let changed = reading
                    .screen_changed_at_ms
                    .or(reading.state_since_ms)
                    .map_or(noted, |changed| changed.max(noted));
                let left = changed
                    .saturating_add(boot_window_ms)
                    .saturating_sub(bus_now);
                u64::try_from(left)
                    .ok()
                    .filter(|&ms| ms > 0)
                    .map(|ms| now.saturating_add(ms))
            })
            .min();
        // A screen that reads as nothing known publishes no further reading either: the row is
        // judged again when it reaches the bound, so the owner is told.
        let unrecognized = rows
            .iter()
            .filter(|row| {
                matches!(
                    row.status,
                    SendStatus::Queued {
                        reason: QueueReason::AgentBusy | QueueReason::AgentBooting
                    }
                )
            })
            .filter_map(|row| delivery::unrecognized_due_in(&self.bus, &row.session_id))
            .filter(|left| !left.is_zero())
            .map(|left| after_to_ms(left + BOOT_QUIET_MARGIN))
            .min();
        // A busy hold no reading ends is re-derived at the bound; a row waiting for its agent to
        // name its conversation is told at the bound.
        let rederive = rows
            .iter()
            .filter_map(|row| match row.status {
                SendStatus::Queued {
                    reason: QueueReason::AgentBusy | QueueReason::PromptOpen,
                } => self
                    .rederive_due_in(&row.session_id)
                    .or(Some(delivery::REDERIVE_BOUND)),
                SendStatus::Queued {
                    reason: QueueReason::AgentBooting,
                } if row.expected_conversation_id.is_some() => {
                    Some(self.identity_due_in(row, now, false))
                }
                SendStatus::Queued {
                    reason: QueueReason::ScreenUnrecognized,
                } => Some(unrecognized_left(&self.bus, row, now)),
                // A draft cleared or a pane resumed may publish no edge: judged again each bound.
                SendStatus::Queued {
                    reason: QueueReason::HumanDraftPresent | QueueReason::Suspended,
                } => Some(delivery::REDERIVE_BOUND),
                _ => None,
            })
            .map(|left| after_to_ms(left + BOOT_QUIET_MARGIN))
            .min();
        let next_timer_ms = scheduled
            .into_iter()
            .chain(booting)
            .chain(unrecognized)
            .chain(rederive)
            .min();
        let mut state = self.state.lock();
        state.pending = pending;
        state.next_timer_ms = next_timer_ms;
        state.timer_dirty = false;
    }

    /// Startup recovery, then a drain of every pane. Rows that were mid-dispatch become `Unknown`.
    pub async fn recover(&self) -> std::result::Result<Vec<QueuedSend>, SendQueueError> {
        let now = self.now();
        let promoted = self.blocking(move |queue| queue.recover(now)).await?;
        let rows = self.read_rows().await?;
        self.update_cached_from_rows(&rows);
        let mut state = self.state.lock();
        state.dirty.extend(
            rows.iter()
                .filter(|row| needs_drain(row))
                .map(|row| row.session_id.clone()),
        );
        Ok(promoted)
    }

    /// Queues the person's message, sent by `submitted_by_device_id` (`None` for the owner), and
    /// tries it right away. Returns the row as it stands after that attempt: `Sent` when the
    /// pane was ready, else `Queued` with why.
    pub async fn submit(
        &self,
        payload: ScheduledSendPayload,
        submitted_by_device_id: Option<String>,
    ) -> std::result::Result<QueuedSend, SendQueueError> {
        let now = self.now();
        let epoch = self.wake_epoch(&payload.session_id);
        let request_id = payload.request_id.clone();
        let session_id = payload.session_id.clone();
        let now_mode = payload.mode == SendMode::Now;
        self.blocking(move |queue| queue.enqueue(&payload, submitted_by_device_id, epoch, now))
            .await?;
        self.drain_sessions([session_id].into_iter().collect())
            .await;
        if now_mode {
            let id = request_id.clone();
            let now = self.now();
            self.blocking(move |queue| queue.decline_now(&id, now))
                .await?;
        }
        // The loop re-arms its timer for a scheduled row.
        self.wake.notify_one();
        self.blocking(move |queue| queue.get(&request_id))
            .await?
            .ok_or(SendQueueError::WorkerFailed)
    }

    /// Queues an answered inbox question for its pane and tries it right away.
    pub async fn mail(
        &self,
        item_id: &str,
    ) -> std::result::Result<Option<QueuedSend>, SendQueueError> {
        let Some(inbox) = self.inbox.clone() else {
            return Ok(None);
        };
        let now = self.now();
        let id = item_id.to_string();
        let row = self
            .blocking(move |queue| queue.enqueue_inbox_mail(&inbox, &id, now))
            .await?;
        if let Some(row) = &row {
            self.drain_sessions([row.session_id.clone()].into_iter().collect())
                .await;
        }
        Ok(row)
    }

    /// Picks up answered questions of `session_id` that became mail for the pane (non-blocking, or
    /// whose blocking caller went away). Already-mailed items are not queued again.
    async fn scan_mail(&self, session_id: &str) {
        let Some(inbox) = self.inbox.clone() else {
            return;
        };
        let now = self.now();
        let session = session_id.to_string();
        let scanned = self
            .blocking(move |queue| {
                let items = queue.mail_candidates(&session)?;
                for item_id in items {
                    queue.enqueue_inbox_mail(&inbox, &item_id, now)?;
                }
                Ok(())
            })
            .await;
        if let Err(error) = scanned {
            tracing::warn!(session_id, %error, "answered inbox mail was not picked up");
        }
    }

    /// Drains every dirty pane: types at most one due row per pane.
    async fn drain(&self) {
        let (dirty, scans) = {
            let mut state = self.state.lock();
            (
                std::mem::take(&mut state.dirty),
                std::mem::take(&mut state.mail_scan),
            )
        };
        for session in &scans {
            self.scan_mail(session).await;
        }
        if !dirty.is_empty() {
            self.drain_sessions(dirty).await;
        }
    }

    /// Drains the named panes.
    pub async fn drain_sessions(&self, sessions: HashSet<String>) {
        let rows = match self.read_rows().await {
            Ok(rows) => rows,
            Err(error) => {
                tracing::warn!(%error, "the send queue could not be read");
                self.state.lock().timer_dirty = true;
                return;
            }
        };
        let mut by_session: BTreeMap<String, Vec<QueuedSend>> = BTreeMap::new();
        for row in rows.iter().filter(|row| needs_drain(row)) {
            by_session
                .entry(row.session_id.clone())
                .or_default()
                .push(row.clone());
        }
        let mut mutated = false;
        for session in sessions {
            if let Some(session_rows) = by_session.get(&session) {
                let step = self.step(&session);
                let _step = step.lock().await;
                mutated = true;
                if let Err(error) = self.drain_session(&session, session_rows).await {
                    tracing::warn!(session_id = %session, %error, "a queued send was not drained");
                }
            }
        }
        if mutated {
            self.refresh_pending().await;
        } else {
            self.update_cached_from_rows(&rows);
        }
    }

    async fn refresh_pending(&self) {
        match self.read_rows().await {
            Ok(rows) => self.update_cached_from_rows(&rows),
            Err(_) => {
                self.state.lock().timer_dirty = true;
            }
        }
    }

    /// The reason the row still waits, or `None` when it is due now. An interrupt row that has
    /// not issued its interrupt is due: the interrupt is what makes the pane ready.
    /// Fails `row` with `code` before anything is typed, and reports it.
    async fn refuse(
        &self,
        row: &QueuedSend,
        code: &str,
        message: String,
        now: u64,
    ) -> std::result::Result<(), SendQueueError> {
        let id = row.request_id.clone();
        if self
            .blocking(move |queue| queue.begin_dispatch(&id, now))
            .await?
            .is_none()
        {
            return Ok(());
        }
        let id = row.request_id.clone();
        let outcome = DispatchOutcome::Refused {
            code: code.to_string(),
            message,
        };
        if let Some(finished) = self
            .blocking(move |queue| queue.finish(&id, outcome, now))
            .await?
        {
            if matches!(finished.status, SendStatus::Failed { .. }) {
                self.report_failed(&finished);
            }
        }
        Ok(())
    }

    fn hold_reason(&self, row: &QueuedSend, now: u64) -> Option<QueueReason> {
        if row.deliver_after_ms.is_some_and(|at| now < at) {
            return Some(QueueReason::ScheduledTime);
        }
        if let Some(epoch) = row.next_wake_epoch {
            let woke = self.state.lock().wakes.get(&row.session_id).copied();
            if !woke.is_some_and(|wake| wake > epoch) {
                return Some(QueueReason::AwaitingNextWake);
            }
        }
        if row.mode == SendMode::Interrupt && row.interrupt_dispatched_at_ms.is_none() {
            return None;
        }
        if let Some(draft) = self.dispatcher.draft_hold(&row.session_id) {
            return Some(draft);
        }
        // "Send now" may type while the agent works; everything else waits for idle. Nothing ever
        // types into a shell, a booting or stopped agent, or an open prompt.
        let mode = if row.immediate {
            delivery::TypingMode::Explicit
        } else {
            delivery::TypingMode::WhenIdle
        };
        self.verdict(row)
            .refusal(mode)
            .map(|refusal| QueueReason::of_gate(&refusal))
    }

    fn verdict(&self, row: &QueuedSend) -> delivery::PaneVerdict {
        delivery::pane_verdict(
            &self.bus,
            &row.session_id,
            &self
                .dispatcher
                .occupant(&row.session_id, row.registry_id.as_deref()),
        )
    }

    /// Removes the files of settled rows. A sent message's files stay until the pane has been
    /// idle again (the agent reads them during that turn).
    async fn release_settled(
        &self,
        session_id: &str,
        rows: &[QueuedSend],
    ) -> std::result::Result<(), SendQueueError> {
        for row in rows.iter().filter(|row| !row.staged_dirs.is_empty()) {
            let settled = match row.status {
                SendStatus::Failed { .. } | SendStatus::Cancelled => true,
                SendStatus::Sent { .. } => delivery::pane_ready(&self.bus, session_id),
                SendStatus::Queued { .. }
                | SendStatus::Dispatching { .. }
                | SendStatus::Unknown { .. } => false,
            };
            if settled {
                let id = row.request_id.clone();
                let now = self.now();
                self.blocking(move |queue| queue.release_files(&id, now))
                    .await?;
            }
        }
        Ok(())
    }

    async fn drain_session(
        &self,
        session_id: &str,
        rows: &[QueuedSend],
    ) -> std::result::Result<(), SendQueueError> {
        self.release_settled(session_id, rows).await?;
        // A pane the daemon will resume is not gone: its rows wait until it runs again, or fail
        // once it will not come back.
        if crate::resume_hold::is_held(session_id) {
            return Ok(());
        }
        if !self.dispatcher.alive(session_id.to_string()).await {
            return self.drain_exited(session_id).await;
        }
        // Dispatches run inline under this pane's step, which this drain holds: a row still
        // `Dispatching` here belongs to a dispatch that was dropped mid-way. It may have typed.
        let mut abandoned = false;
        for stale in rows
            .iter()
            .filter(|row| matches!(row.status, SendStatus::Dispatching { .. }))
        {
            let id = stale.request_id.clone();
            let now = self.now();
            self.blocking(move |queue| queue.abandon_dispatch(&id, now))
                .await?;
            abandoned = true;
        }
        if abandoned {
            return Ok(());
        }
        // The verdict refreshes which agent holds the pane (and drops the conversation of one
        // that left) before anything is bound to it.
        delivery::pane_verdict(
            &self.bus,
            session_id,
            &self.dispatcher.occupant(session_id, None),
        );
        let agent = self.bus.agent_mark(session_id);
        let current = self
            .bus
            .provider_session_id(session_id)
            .or_else(|| self.dispatcher.provider_session_id(session_id));
        let bound;
        let mut rows = rows;
        if let Some(conversation) = current.clone() {
            if rows
                .iter()
                .any(|row| row.chat && row.expected_conversation_id.is_none())
            {
                let session = session_id.to_string();
                let now = self.now();
                let mark = agent.clone();
                self.blocking(move |queue| {
                    queue.bind_conversation(&session, &conversation, mark.as_deref(), now)
                })
                .await?;
                let mut fresh = self.blocking(|queue| queue.rows()).await?;
                fresh.retain(|row| row.session_id == session_id && needs_drain(row));
                bound = fresh;
                rows = &bound;
            }
        }
        for held in rows.iter().filter(|row| {
            matches!(row.status, SendStatus::Queued { .. })
                && conversation_changed(row, current.as_deref(), agent.as_deref())
        }) {
            let id = held.request_id.clone();
            let now = self.now();
            self.blocking(move |queue| queue.hold(&id, QueueReason::ConversationChanged, now))
                .await?;
        }
        let Some(row) = next_queued(rows, current.as_deref(), agent.as_deref()) else {
            return Ok(());
        };
        let now = self.now();
        let mut held = self.hold_reason(row, now);
        // The one re-derivation of a busy hold: past the bound, the pane's own evidence decides
        // instead of a reading it may never publish (a reload, a stalled reporter, an answer).
        if matches!(held, Some(QueueReason::AgentBusy | QueueReason::PromptOpen))
            && self.rederive_due_in(session_id) == Some(Duration::ZERO)
        {
            self.state
                .lock()
                .rederived
                .insert(session_id.to_string(), tokio::time::Instant::now());
            held = match self.dispatcher.rederive_busy(session_id.to_string()).await {
                delivery::Rederived::Held => held,
                delivery::Rederived::Ready => self.hold_reason(row, now),
                // Nothing to judge by: the row fails with the reason, having typed nothing,
                // instead of waiting for evidence that may never come.
                delivery::Rederived::Unreadable => {
                    let message = "the agent's state could not be read from its transcript or \
                                   screen; nothing was typed, send it again";
                    self.refuse(row, delivery::SCREEN_UNRECOGNIZED, message.into(), now)
                        .await?;
                    return Ok(());
                }
            };
        }
        // A screen that reads as nothing known (a trust, login or update screen, an unknown
        // dialog) is never typed into, and the row does not wait for it past its bound either.
        if held == Some(QueueReason::ScreenUnrecognized)
            && unrecognized_left(&self.bus, row, now).is_zero()
        {
            let message = delivery::GateRefusal::Unrecognized.message();
            self.refuse(row, delivery::SCREEN_UNRECOGNIZED, message, now)
                .await?;
            return Ok(());
        }
        // A ready reading is checked against the transcript before waiting text goes in: a
        // duplicated idle or one adopted over a handover must not type into a running turn.
        if held.is_none()
            && !row.immediate
            && row.mode != SendMode::Interrupt
            && self.dispatcher.turn_open(session_id.to_string()).await
        {
            held = Some(QueueReason::AgentBusy);
        }
        if let Some(reason) = held {
            let id = row.request_id.clone();
            self.blocking(move |queue| queue.hold(&id, reason, now))
                .await?;
            return Ok(());
        }
        if let Some(expected) = row.expected_conversation_id.as_deref() {
            let fallback = self.dispatcher.provider_session_id(session_id);
            if let Err(guard_err) =
                self.bus
                    .check_expected_conversation_id(session_id, expected, fallback.as_deref())
            {
                // A starting agent names its conversation a little after it is ready (LiveA2:
                // 25 s to start). A booting agent is held above for its whole start; from the
                // moment it reads ready the row waits up to the bound, then the sender is told.
                if matches!(
                    guard_err,
                    crate::events::ConversationGuardError::IdentityUnknown { .. }
                ) && self.identity_due_in(row, now, true) > Duration::ZERO
                {
                    let id = row.request_id.clone();
                    self.blocking(move |queue| queue.hold(&id, QueueReason::AgentBooting, now))
                        .await?;
                    return Ok(());
                }
                self.refuse(row, guard_err.code(), guard_err.message(), now)
                    .await?;
                return Ok(());
            }
        }
        if row.mode == SendMode::Interrupt && row.interrupt_dispatched_at_ms.is_none() {
            // The interrupt key goes only to an agent that can take it: never to a shell, a
            // booting or stopped agent, or over an open prompt.
            if let Some(refusal) = self.verdict(row).refusal(delivery::TypingMode::Explicit) {
                let id = row.request_id.clone();
                let reason = QueueReason::of_gate(&refusal);
                self.blocking(move |queue| queue.hold(&id, reason, now))
                    .await?;
                return Ok(());
            }
            let id = row.request_id.clone();
            // Durable before the key goes out, so a restart never interrupts twice.
            if self
                .blocking(move |queue| queue.mark_interrupt(&id, now))
                .await?
            {
                if let Err(error) = self
                    .dispatcher
                    .interrupt(session_id.to_string(), row.request_id.clone())
                    .await
                {
                    tracing::warn!(session_id, %error, "the interrupt of a queued send was refused");
                }
                delivery::wait_until_ready(&self.bus, session_id, delivery::PANE_READY_WAIT).await;
            }
            let now = self.now();
            let held = self.dispatcher.draft_hold(session_id).or_else(|| {
                self.verdict(row)
                    .refusal(delivery::TypingMode::WhenIdle)
                    .map(|refusal| QueueReason::of_gate(&refusal))
            });
            if let Some(reason) = held {
                let id = row.request_id.clone();
                self.blocking(move |queue| queue.hold(&id, reason, now))
                    .await?;
                return Ok(());
            }
        }
        let now = self.now();
        let id = row.request_id.clone();
        let Some(dispatching) = self
            .blocking(move |queue| queue.begin_dispatch(&id, now))
            .await?
        else {
            return Ok(());
        };
        let outcome = self.dispatcher.deliver(dispatching).await;
        let now = self.now();
        let id = row.request_id.clone();
        if let Some(finished) = self
            .blocking(move |queue| queue.finish(&id, outcome, now))
            .await?
        {
            if matches!(finished.status, SendStatus::Failed { .. }) {
                self.report_failed(&finished);
            }
        }
        Ok(())
    }

    /// A pane that is gone: its waiting rows fail and every row's files are removed. An
    /// unconfirmed row stays, with its text, for the person to discard.
    async fn drain_exited(&self, session_id: &str) -> std::result::Result<(), SendQueueError> {
        let now = self.now();
        let session = session_id.to_string();
        for failed in self
            .blocking(move |queue| queue.fail_session(&session, now))
            .await?
        {
            self.report_failed(&failed);
        }
        let holding: Vec<String> = self
            .blocking(|queue| queue.rows())
            .await?
            .into_iter()
            .filter(|row| row.session_id == session_id && !row.staged_dirs.is_empty())
            .map(|row| row.request_id)
            .collect();
        for id in holding {
            let now = self.now();
            self.blocking(move |queue| queue.release_files(&id, now))
                .await?;
        }
        Ok(())
    }

    fn report_failed(&self, row: &QueuedSend) {
        if let SendStatus::Failed { code, message } = &row.status {
            self.dispatcher.mutation_failed(MutationFailedEvent {
                request_id: row.request_id.clone(),
                kind: match row.kind {
                    SendKind::UserMessage => super::TeamMachineOp::ScheduledSend.op_name().into(),
                    SendKind::InboxMail { .. } => "inboxMail".into(),
                },
                code: code.clone(),
                message: message.clone(),
                rollback_revision: None,
            });
        }
    }

    /// The earliest scheduled row, as a timer deadline; or, sooner, the moment a row held while its
    /// pane's screen reads as nothing known reaches [`delivery::UNRECOGNIZED_SCREEN_BOUND`]; or the
    /// moment a row held while its
    /// pane's agent starts may be due. An agent that does not report its own state is up once its
    /// idle screen stayed quiet for [`delivery::UNVERIFIED_BOOT_QUIET`], and a quiet screen
    /// publishes no further reading, so no edge would ever judge that row again (row 6 of the
    /// sps-iv2 live run: a worker's task stayed queued for the agent's start until the run ended).
    async fn next_timer(&self) -> Option<tokio::time::Instant> {
        let (dirty, cached) = {
            let state = self.state.lock();
            (state.timer_dirty, state.next_timer_ms)
        };
        let at = if dirty {
            let rows = self.read_rows().await.ok()?;
            self.update_cached_from_rows(&rows);
            let next_ms = self.state.lock().next_timer_ms;
            next_ms?
        } else {
            cached?
        };
        let now = self.now();
        Some(tokio::time::Instant::now() + Duration::from_millis(at.saturating_sub(now)))
    }

    /// The worker loop. It subscribes to the observer before it reads anything, then drains on
    /// each edge, each poke and the one timer armed to the earliest scheduled row. There is no
    /// polling interval: with nothing due and nothing scheduled it only waits.
    pub async fn run(self: Arc<Self>) {
        let mut observations = self.bus.subscribe();
        let mut removals = self.bus.subscribe_removals();
        let mut resumes = crate::resume_hold::holds().subscribe();
        if let Err(error) = self.recover().await {
            tracing::warn!(%error, "the send queue was not recovered");
        }
        loop {
            self.drain().await;
            let timer = self.next_timer().await;
            let sleep = async {
                match timer {
                    Some(at) => tokio::time::sleep_until(at).await,
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                received = observations.recv() => match received {
                    Ok(observation) => self.observe(&observation),
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                        let mut state = self.state.lock();
                        let pending: Vec<String> = state.pending.iter().cloned().collect();
                        state.dirty.extend(pending);
                        state.timer_dirty = true;
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
                },
                removed = removals.recv() => match removed {
                    Ok((session_id, _)) => self.session_exited(&session_id),
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => self.poke_pending(),
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
                },
                released = resumes.recv() => match released {
                    Ok(crate::resume_hold::Released::Session(session_id)) => self.poke(&session_id),
                    Ok(crate::resume_hold::Released::All)
                    | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => self.poke_pending(),
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
                },
                () = self.wake.notified() => {}
                () = sleep => {
                    let mut state = self.state.lock();
                    let pending: Vec<String> = state.pending.iter().cloned().collect();
                    state.dirty.extend(pending);
                    state.timer_dirty = true;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::events::ObservationDraft;
    use crate::inbox::{canonical_secret_aad, AnswerPayload, OpenAskRequest, SealedSecretEnvelope};
    use crate::{AgentStateSource, AgentTier};
    use base64::{engine::general_purpose::STANDARD, Engine as _};
    use std::collections::VecDeque;
    use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering::SeqCst};
    use tokio::sync::mpsc;

    const SESSION: &str = "pane-1";

    fn reading(session: &str, state: AgentControlState) -> ObservationDraft {
        ObservationDraft {
            session_id: session.into(),
            state,
            state_source: AgentStateSource::Screen,
            tier: AgentTier::Screen,
            prompt_id: None,
            kind: None,
            screen_revision: Some(format!("{state:?}")),
            workspace_id: None,
            outcome: None,
            interrupted: false,
            lease_expires_at_ms: None,
        }
    }

    struct Fake {
        bus: Arc<AgentEventBus>,
        outcomes: Mutex<VecDeque<DispatchOutcome>>,
        delivered: mpsc::UnboundedSender<String>,
        texts: Mutex<Vec<String>>,
        interrupts: AtomicUsize,
        draft: Mutex<Option<QueueReason>>,
        alive: AtomicBool,
        occupant: Mutex<delivery::PaneOccupant>,
        failed: Mutex<Vec<MutationFailedEvent>>,
        /// What the pane's evidence says once a busy hold is re-derived.
        rederived: Mutex<Option<delivery::Rederived>>,
    }

    impl SendDispatcher for Fake {
        fn rederive_busy(&self, _session_id: String) -> BoxFuture<'static, delivery::Rederived> {
            let rederived = self.rederived.lock().unwrap_or(delivery::Rederived::Held);
            Box::pin(async move { rederived })
        }

        fn deliver(&self, row: QueuedSend) -> BoxFuture<'static, DispatchOutcome> {
            self.texts.lock().push(row.text.clone());
            let _ = self.delivered.send(row.request_id.clone());
            let outcome = self.outcomes.lock().pop_front().unwrap_or_else(|| {
                DispatchOutcome::Delivered(SentReceipt {
                    request_id: row.request_id.clone(),
                    session_id: Some(row.session_id.clone()),
                    run_id: None,
                })
            });
            Box::pin(async move { outcome })
        }

        fn interrupt(
            &self,
            session_id: String,
            _request_id: String,
        ) -> BoxFuture<'static, std::result::Result<(), String>> {
            self.interrupts.fetch_add(1, SeqCst);
            // The provider stops its turn: the pane reads idle.
            self.bus
                .publish(reading(&session_id, AgentControlState::Idle));
            Box::pin(async { Ok(()) })
        }

        fn draft_hold(&self, _session_id: &str) -> Option<QueueReason> {
            *self.draft.lock()
        }

        fn alive(&self, _session_id: String) -> BoxFuture<'static, bool> {
            let alive = self.alive.load(SeqCst);
            Box::pin(async move { alive })
        }

        fn occupant(
            &self,
            _session_id: &str,
            _named_registry: Option<&str>,
        ) -> delivery::PaneOccupant {
            self.occupant.lock().clone()
        }

        fn mutation_failed(&self, event: MutationFailedEvent) {
            self.failed.lock().push(event);
        }
    }

    struct Fixture {
        _dir: tempfile::TempDir,
        worker: Arc<SendQueueWorker>,
        fake: Arc<Fake>,
        delivered: mpsc::UnboundedReceiver<String>,
        inbox: InboxStore,
        bus: Arc<AgentEventBus>,
    }

    impl Fixture {
        fn new(clock: Arc<dyn Fn() -> u64 + Send + Sync>) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let store = Arc::new(
                CompanionStateStore::open(dir.path().join("team-machine-state.v1.json")).unwrap(),
            );
            let inbox = InboxStore::new(Arc::clone(&store));
            let bus = Arc::new(AgentEventBus::new(64));
            let (sender, delivered) = mpsc::unbounded_channel();
            let fake = Arc::new(Fake {
                bus: Arc::clone(&bus),
                outcomes: Mutex::new(VecDeque::new()),
                delivered: sender,
                texts: Mutex::new(Vec::new()),
                interrupts: AtomicUsize::new(0),
                draft: Mutex::new(None),
                alive: AtomicBool::new(true),
                occupant: Mutex::new(delivery::PaneOccupant::Agent {
                    registry: "claude".into(),
                    reported: true,
                }),
                failed: Mutex::new(Vec::new()),
                rederived: Mutex::new(None),
            });
            let worker = SendQueueWorker::new(
                SendQueueStore::new(store),
                Some(inbox.clone()),
                Arc::clone(&bus),
                Arc::clone(&fake) as Arc<dyn SendDispatcher>,
                clock,
            );
            Self {
                _dir: dir,
                worker,
                fake,
                delivered,
                inbox,
                bus,
            }
        }

        fn at(ms: &Arc<AtomicU64>) -> Self {
            let ms = Arc::clone(ms);
            Self::new(Arc::new(move || ms.load(SeqCst)))
        }

        fn row(&self, request_id: &str) -> QueuedSend {
            self.worker
                .store()
                .get(request_id)
                .unwrap()
                .expect("the row")
        }

        fn deliveries(&mut self) -> Vec<String> {
            std::iter::from_fn(|| self.delivered.try_recv().ok()).collect()
        }

        /// One observer reading, folded into the worker's edges as its loop would.
        fn read(&self, state: AgentControlState) {
            let observation = self.bus.publish(reading(SESSION, state));
            self.worker.observe(&observation);
        }
    }

    fn send(request_id: &str, mode: SendMode) -> ScheduledSendPayload {
        ScheduledSendPayload {
            request_id: request_id.into(),
            session_id: SESSION.into(),
            text: "run the tests".into(),
            mode,
            expected_conversation_id: None,
            receipt: false,
        }
    }

    fn clock() -> Arc<AtomicU64> {
        Arc::new(AtomicU64::new(1_000))
    }

    #[tokio::test]
    async fn a_busy_pane_queues_and_its_idle_edge_delivers_exactly_once() {
        let mut fx = Fixture::at(&clock());
        fx.read(AgentControlState::Working);
        let row = fx
            .worker
            .submit(send("r-busy", SendMode::AfterTurn), None)
            .await
            .unwrap();
        assert_eq!(
            row.status,
            SendStatus::Queued {
                reason: QueueReason::AgentBusy
            }
        );
        assert_eq!(
            row.status.canonical(),
            CanonicalDeliveryState::Queued {
                reason: "AGENT_BUSY".into()
            }
        );
        assert!(fx.deliveries().is_empty());

        // The loop subscribes first and then reads the queue, so an idle edge that landed before
        // it started is still seen: its startup drain finds the pane ready.
        fx.bus.publish(reading(SESSION, AgentControlState::Idle));
        tokio::spawn(Arc::clone(&fx.worker).run());
        let delivered = tokio::time::timeout(Duration::from_secs(10), fx.delivered.recv())
            .await
            .expect("the idle edge drains");
        assert_eq!(delivered.as_deref(), Some("r-busy"));

        fx.read(AgentControlState::Working);
        fx.read(AgentControlState::Idle);
        fx.worker.drain().await;
        assert!(
            fx.deliveries().is_empty(),
            "a sent row is never typed again"
        );
        assert!(matches!(fx.row("r-busy").status, SendStatus::Sent { .. }));
        assert_eq!(fx.row("r-busy").attempts, 1);
    }

    #[tokio::test]
    async fn a_human_draft_holds_the_send_until_enter_clears_it() {
        let mut fx = Fixture::at(&clock());
        fx.read(AgentControlState::Idle);
        *fx.fake.draft.lock() = Some(QueueReason::HumanDraftPresent);
        let row = fx
            .worker
            .submit(send("r-draft", SendMode::AfterTurn), None)
            .await
            .unwrap();
        assert_eq!(
            row.status,
            SendStatus::Queued {
                reason: QueueReason::HumanDraftPresent
            }
        );
        assert!(fx.deliveries().is_empty(), "a draft is never clobbered");

        *fx.fake.draft.lock() = None;
        fx.worker.note_draft_edge(SESSION, false);
        fx.worker.drain().await;
        assert_eq!(fx.deliveries(), vec!["r-draft".to_string()]);
        fx.worker.note_draft_edge(SESSION, false);
        fx.worker.drain().await;
        assert!(fx.deliveries().is_empty());
        assert!(matches!(fx.row("r-draft").status, SendStatus::Sent { .. }));
    }

    #[tokio::test(start_paused = true)]
    async fn an_at_ms_send_waits_for_its_time_on_one_armed_timer() {
        const BASE: u64 = 1_700_000_000_000;
        let start = tokio::time::Instant::now();
        let mut fx = Fixture::new(Arc::new(move || BASE + start.elapsed().as_millis() as u64));
        fx.read(AgentControlState::Idle);
        let row = fx
            .worker
            .submit(send("r-at", SendMode::AtMs(BASE + 5_000)), None)
            .await
            .unwrap();
        assert_eq!(
            row.status,
            SendStatus::Queued {
                reason: QueueReason::ScheduledTime
            }
        );
        assert!(fx.deliveries().is_empty());

        tokio::spawn(Arc::clone(&fx.worker).run());
        let delivered = tokio::time::timeout(Duration::from_secs(60), fx.delivered.recv())
            .await
            .expect("the timer fires");
        assert_eq!(delivered.as_deref(), Some("r-at"));
        assert!(
            start.elapsed() >= Duration::from_millis(5_000),
            "never before its time"
        );
    }

    #[tokio::test]
    async fn a_next_wake_send_waits_for_a_strictly_later_wake() {
        let now = clock();
        let mut fx = Fixture::at(&now);
        fx.read(AgentControlState::Idle);
        let row = fx
            .worker
            .submit(send("r-wake", SendMode::NextWake), None)
            .await
            .unwrap();
        assert_eq!(
            row.status,
            SendStatus::Queued {
                reason: QueueReason::AwaitingNextWake
            }
        );

        fx.worker.note_wake(SESSION);
        fx.worker.drain().await;
        assert!(
            fx.deliveries().is_empty(),
            "a wake at the enqueue epoch is not a later one"
        );

        now.store(1_001, SeqCst);
        fx.worker.note_wake(SESSION);
        fx.worker.drain().await;
        assert_eq!(fx.deliveries(), vec!["r-wake".to_string()]);
    }

    #[tokio::test]
    async fn an_interrupt_stops_once_then_respects_the_draft() {
        let mut fx = Fixture::at(&clock());
        fx.read(AgentControlState::Working);
        *fx.fake.draft.lock() = Some(QueueReason::HumanDraftUnknown);
        let row = fx
            .worker
            .submit(send("r-int", SendMode::Interrupt), None)
            .await
            .unwrap();
        assert_eq!(fx.fake.interrupts.load(SeqCst), 1);
        assert_eq!(
            row.status,
            SendStatus::Queued {
                reason: QueueReason::HumanDraftUnknown
            }
        );
        assert!(row.interrupt_dispatched_at_ms.is_some());
        assert!(fx.deliveries().is_empty());

        *fx.fake.draft.lock() = None;
        fx.worker.note_draft_edge(SESSION, false);
        fx.worker.drain().await;
        assert_eq!(fx.deliveries(), vec!["r-int".to_string()]);
        assert_eq!(
            fx.fake.interrupts.load(SeqCst),
            1,
            "the interrupt is never issued twice"
        );
    }

    #[tokio::test]
    async fn an_uncertain_dispatch_is_terminal_unknown_and_never_resent() {
        let mut fx = Fixture::at(&clock());
        fx.read(AgentControlState::Idle);
        fx.fake.outcomes.lock().push_back(DispatchOutcome::Unknown {
            code: ferryx_hub_proto::agent_control::OPERATION_OUTCOME_UNKNOWN.into(),
            message: "writer deadline".into(),
        });
        let row = fx
            .worker
            .submit(send("r-unknown", SendMode::AfterTurn), None)
            .await
            .unwrap();
        assert!(matches!(row.status, SendStatus::Unknown { .. }));
        assert!(row.status.canonical().is_held());

        for _ in 0..3 {
            fx.read(AgentControlState::Working);
            fx.read(AgentControlState::Idle);
            fx.worker.poke(SESSION);
            fx.worker.drain().await;
        }
        assert_eq!(
            fx.deliveries(),
            vec!["r-unknown".to_string()],
            "zero retries"
        );
        assert!(
            fx.fake.failed.lock().is_empty(),
            "an unknown outcome is not a failure"
        );
    }

    #[tokio::test]
    async fn a_pre_write_refusal_requeues_and_a_later_edge_delivers() {
        let mut fx = Fixture::at(&clock());
        fx.read(AgentControlState::Idle);
        fx.fake
            .outcomes
            .lock()
            .push_back(DispatchOutcome::NotReady(QueueReason::OfflineOrThrottled));
        let row = fx
            .worker
            .submit(send("r-retry", SendMode::AfterTurn), None)
            .await
            .unwrap();
        assert_eq!(
            row.status,
            SendStatus::Queued {
                reason: QueueReason::OfflineOrThrottled
            }
        );
        assert_eq!(row.attempts, 1);

        fx.worker.poke(SESSION);
        fx.worker.drain().await;
        assert_eq!(fx.deliveries().len(), 2);
        assert!(matches!(fx.row("r-retry").status, SendStatus::Sent { .. }));
    }

    #[tokio::test]
    async fn session_exit_and_terminal_refusals_fail_with_a_mutation_failed_event() {
        let fx = Fixture::at(&clock());
        fx.read(AgentControlState::Working);
        fx.worker
            .submit(send("r-exit", SendMode::AfterTurn), None)
            .await
            .unwrap();
        fx.fake.alive.store(false, SeqCst);
        fx.worker.session_exited(SESSION);
        fx.worker.drain().await;
        assert_eq!(
            fx.row("r-exit").status,
            SendStatus::Failed {
                code: SESSION_EXITED.into(),
                message: "the pane exited before the send was typed".into()
            }
        );
        let failed = fx.fake.failed.lock().clone();
        assert_eq!(failed.len(), 1);
        assert_eq!(
            (
                failed[0].request_id.as_str(),
                failed[0].kind.as_str(),
                failed[0].code.as_str()
            ),
            ("r-exit", "scheduledSend", SESSION_EXITED)
        );

        fx.fake.alive.store(true, SeqCst);
        fx.read(AgentControlState::Idle);
        fx.fake.outcomes.lock().push_back(DispatchOutcome::Refused {
            code: UNAUTHORIZED.into(),
            message: "revoked".into(),
        });
        let row = fx
            .worker
            .submit(send("r-refused", SendMode::AfterTurn), None)
            .await
            .unwrap();
        assert!(matches!(row.status, SendStatus::Failed { ref code, .. } if code == UNAUTHORIZED));
        assert_eq!(fx.fake.failed.lock().len(), 2);
    }

    #[test]
    fn recovery_promotes_dispatching_to_unknown_and_keeps_queued_rows() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(CompanionStateStore::open(dir.path().join("state.json")).unwrap());
        let queue = SendQueueStore::new(Arc::clone(&store));
        queue
            .enqueue(&send("r-flight", SendMode::AfterTurn), None, 0, 10)
            .unwrap();
        queue
            .enqueue(&send("r-waiting", SendMode::AfterTurn), None, 0, 11)
            .unwrap();
        assert!(queue.begin_dispatch("r-flight", 12).unwrap().is_some());
        assert!(
            queue.begin_dispatch("r-flight", 12).unwrap().is_none(),
            "one dispatch per row"
        );

        let reopened = SendQueueStore::new(Arc::new(
            CompanionStateStore::open(dir.path().join("state.json")).unwrap(),
        ));
        let promoted = reopened.recover(20).unwrap();
        assert_eq!(
            promoted
                .iter()
                .map(|row| row.request_id.as_str())
                .collect::<Vec<_>>(),
            vec!["r-flight"]
        );
        assert!(matches!(
            reopened.get("r-flight").unwrap().unwrap().status,
            SendStatus::Unknown { .. }
        ));
        assert!(matches!(
            reopened.get("r-waiting").unwrap().unwrap().status,
            SendStatus::Queued { .. }
        ));
        let slot = &store.snapshot().unwrap().pending_sends["send-queue-v1:r-flight"];
        assert!(slot.outcome_unknown && !slot.awaiting_dispatch);
    }

    #[test]
    fn a_reused_request_id_for_another_send_conflicts() {
        let dir = tempfile::tempdir().unwrap();
        let queue = SendQueueStore::new(Arc::new(
            CompanionStateStore::open(dir.path().join("state.json")).unwrap(),
        ));
        queue
            .enqueue(&send("r-1", SendMode::AfterTurn), None, 0, 10)
            .unwrap();
        assert!(
            queue
                .enqueue(&send("r-1", SendMode::AfterTurn), None, 0, 11)
                .is_ok(),
            "a replay returns the row"
        );
        assert!(matches!(
            queue.enqueue(&send("r-1", SendMode::Interrupt), None, 0, 12),
            Err(SendQueueError::RequestConflict)
        ));
        assert!(
            matches!(
                queue.enqueue(
                    &send("r-1", SendMode::AfterTurn),
                    Some("dev-2".into()),
                    0,
                    13
                ),
                Err(SendQueueError::RequestConflict)
            ),
            "another sender's replay never takes over the row"
        );
        assert_eq!(queue.rows().unwrap().len(), 1);
    }

    #[test]
    fn a_replay_after_conversation_is_learned_returns_the_existing_row() {
        let dir = tempfile::tempdir().unwrap();
        let queue = SendQueueStore::new(Arc::new(
            CompanionStateStore::open(dir.path().join("state.json")).unwrap(),
        ));
        let first = queue
            .enqueue(&send("r-learn", SendMode::AfterTurn), None, 0, 10)
            .unwrap();
        let mut with_conv = send("r-learn", SendMode::AfterTurn);
        with_conv.expected_conversation_id = Some("conv-1".into());
        let replayed = queue.enqueue(&with_conv, None, 0, 11).unwrap();
        assert_eq!(replayed.created_at_ms, first.created_at_ms);

        let mut bound = send("r-bound", SendMode::AfterTurn);
        bound.expected_conversation_id = Some("conv-1".into());
        queue.enqueue(&bound, None, 0, 12).unwrap();
        assert!(
            queue
                .enqueue(&send("r-bound", SendMode::AfterTurn), None, 0, 13)
                .is_ok(),
            "replay without conversation matches the bound row"
        );
        let mut other_conv = send("r-bound", SendMode::AfterTurn);
        other_conv.expected_conversation_id = Some("conv-2".into());
        assert!(matches!(
            queue.enqueue(&other_conv, None, 0, 14),
            Err(SendQueueError::RequestConflict)
        ));
    }

    #[test]
    fn every_delivery_answer_maps_to_one_row_transition() {
        let refusal = |code: ScopeErrorCode, details: serde_json::Value| {
            Err(ScopeError {
                code,
                message: "m".into(),
                retryable: false,
                details,
            })
        };
        assert!(matches!(
            classify_delivery(
                "r",
                "s",
                Ok(DeliveryReport::Started {
                    request_id: "r".into(),
                    session_id: "s".into(),
                    run_id: "run".into()
                })
            ),
            DispatchOutcome::Delivered(SentReceipt {
                run_id: Some(_),
                ..
            })
        ));
        assert!(matches!(
            classify_delivery(
                "r",
                "s",
                Ok(DeliveryReport::Accepted {
                    request_id: "r".into(),
                    session_id: "s".into(),
                    code: "TURN_NOT_OBSERVED".into()
                })
            ),
            DispatchOutcome::Delivered(SentReceipt { run_id: None, .. })
        ));
        assert_eq!(
            classify_delivery(
                "r",
                "s",
                Ok(DeliveryReport::NotReady {
                    request_id: "r".into(),
                    session_id: "s".into(),
                    code: "PANE_NOT_READY".into(),
                    message: None
                })
            ),
            DispatchOutcome::NotReady(QueueReason::AgentBusy)
        );
        assert_eq!(
            classify_delivery(
                "r",
                "s",
                refusal(
                    ScopeErrorCode::ControlConflict,
                    serde_json::json!({ "refusalCode": "HUMAN_DRAFT_UNKNOWN" })
                )
            ),
            DispatchOutcome::NotReady(QueueReason::HumanDraftUnknown)
        );
        assert!(matches!(
            classify_delivery(
                "r",
                "s",
                refusal(
                    ScopeErrorCode::OperationOutcomeUnknown,
                    serde_json::Value::Null
                )
            ),
            DispatchOutcome::Unknown { .. }
        ));
        assert!(matches!(
            classify_delivery("r", "s", refusal(ScopeErrorCode::NotFound, serde_json::Value::Null)),
            DispatchOutcome::Refused { ref code, .. } if code == SESSION_EXITED
        ));
        assert!(matches!(
            classify_delivery("r", "s", refusal(ScopeErrorCode::Forbidden, serde_json::Value::Null)),
            DispatchOutcome::Refused { ref code, .. } if code == UNAUTHORIZED
        ));
    }

    fn question(request_id: &str, blocking: bool) -> OpenAskRequest {
        OpenAskRequest {
            request_id: request_id.into(),
            session_id: SESSION.into(),
            kind: InboxKind::Question,
            question: "Ship   it?".into(),
            options: Vec::new(),
            blocking,
            replace_key: None,
        }
    }

    fn yes() -> AnswerPayload {
        AnswerPayload {
            answer: Some("yes".into()),
            sealed_payload: None,
        }
    }

    #[tokio::test]
    async fn a_secret_request_can_never_enter_the_send_queue() {
        let fx = Fixture::at(&clock());
        let item = fx
            .inbox
            .open_ask(
                OpenAskRequest {
                    kind: InboxKind::SecretRequest {
                        secret_name: "TOKEN".into(),
                        ephemeral_pubkey_b64: STANDARD.encode([7; 32]),
                        machine_attach_pubkey_b64: STANDARD.encode([9; 32]),
                    },
                    ..question("secret", true)
                },
                10,
            )
            .unwrap();
        let sealed = SealedSecretEnvelope {
            version: 1,
            sender_ephemeral_pubkey_b64: STANDARD.encode([8; 32]),
            nonce_b64: STANDARD.encode([1; 24]),
            ciphertext_b64: STANDARD.encode([2; 32]),
            aad_sha256: format!(
                "{:x}",
                Sha256::digest(canonical_secret_aad(&[9; 32], &item.item_id, "TOKEN"))
            ),
        };
        fx.inbox
            .answer_ask(
                &item.item_id,
                "answer",
                AnswerPayload {
                    answer: None,
                    sealed_payload: Some(sealed),
                },
                11,
            )
            .unwrap();
        fx.inbox.mark_caller_detached(&item.item_id, 12).unwrap();
        assert!(matches!(
            fx.worker.mail(&item.item_id).await,
            Err(SendQueueError::SecretMailForbidden)
        ));
        assert!(fx.worker.store().rows().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_connected_blocking_caller_keeps_its_answer_off_the_mailbox() {
        let fx = Fixture::at(&clock());
        let item = fx.inbox.open_ask(question("blocking", true), 10).unwrap();
        fx.inbox
            .answer_ask(&item.item_id, "answer", yes(), 11)
            .unwrap();
        assert!(fx.worker.mail(&item.item_id).await.unwrap().is_none());
        assert_eq!(
            fx.inbox
                .claim_delivery_channel(&item.item_id, DeliveryChannel::BlockingCliStdout)
                .unwrap(),
            DeliveryChannel::BlockingCliStdout
        );
        fx.inbox.mark_caller_detached(&item.item_id, 12).unwrap();
        assert!(
            fx.worker.mail(&item.item_id).await.unwrap().is_none(),
            "stdout XOR mailbox"
        );
        assert!(fx.worker.store().rows().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_detached_blocking_caller_gets_its_answer_mailed_once_on_the_idle_edge() {
        let mut fx = Fixture::at(&clock());
        fx.read(AgentControlState::Working);
        let item = fx.inbox.open_ask(question("detached", true), 10).unwrap();
        fx.inbox
            .answer_ask(&item.item_id, "answer", yes(), 11)
            .unwrap();
        fx.inbox.mark_caller_detached(&item.item_id, 12).unwrap();

        fx.read(AgentControlState::Idle);
        fx.worker.drain().await;
        assert_eq!(
            fx.deliveries(),
            vec![format!("inbox-mail:{}", item.item_id)]
        );
        let expected = format!(
            "The user answered your question \"Ship it?\" ({}): yes",
            item.item_id
        );
        assert_eq!(fx.fake.texts.lock().clone(), vec![expected]);

        fx.read(AgentControlState::Working);
        fx.read(AgentControlState::Idle);
        fx.worker.drain().await;
        assert!(fx.deliveries().is_empty(), "one mail per item");
        let rows = fx.worker.store().rows().unwrap();
        assert_eq!(rows.len(), 1);
        assert!(
            matches!(&rows[0].kind, SendKind::InboxMail { mail_key, .. } if *mail_key == format!("inbox-answer:{}", item.item_id))
        );
    }

    #[tokio::test]
    async fn conversation_guard_blocks_queued_interrupt_and_after_turn_on_rotation() {
        let mut fx = Fixture::at(&clock());
        fx.bus.set_provider_session_id(SESSION, Some("conv-A"));
        fx.read(AgentControlState::Working);

        let mut payload = send("req-rot-1", SendMode::AfterTurn);
        payload.expected_conversation_id = Some("conv-A".into());
        fx.worker.submit(payload, None).await.unwrap();

        // Conversation rotates while queued before the pane reaches idle.
        fx.bus.set_provider_session_id(SESSION, Some("conv-B"));
        fx.read(AgentControlState::Idle);
        fx.worker.drain().await;

        // 0 bytes delivered; row failed with CONVERSATION_MISMATCH.
        assert!(
            fx.deliveries().is_empty(),
            "must deliver 0 bytes on mismatch"
        );
        assert_eq!(fx.fake.interrupts.load(SeqCst), 0);
        let row = fx.row("req-rot-1");
        assert!(
            matches!(&row.status, SendStatus::Failed { code, .. } if code == crate::CONVERSATION_MISMATCH_CODE),
            "expected CONVERSATION_MISMATCH failure, got {:?}",
            row.status
        );

        // Interrupt mode must ALSO refuse before sending Ctrl-C when rotated.
        fx.read(AgentControlState::Working);
        let mut int_payload = send("req-rot-2", SendMode::Interrupt);
        int_payload.expected_conversation_id = Some("conv-A".into());
        fx.worker.submit(int_payload, None).await.unwrap();
        fx.worker.drain().await;

        assert_eq!(
            fx.fake.interrupts.load(SeqCst),
            0,
            "must not send Ctrl-C when conversation rotated"
        );
        assert!(fx.deliveries().is_empty());
        let int_row = fx.row("req-rot-2");
        assert!(
            matches!(&int_row.status, SendStatus::Failed { code, .. } if code == crate::CONVERSATION_MISMATCH_CODE),
            "expected CONVERSATION_MISMATCH failure on interrupt, got {:?}",
            int_row.status
        );
    }

    #[tokio::test]
    async fn next_timer_avoids_disk_snapshot_storm_on_idle_observations() {
        let fx = Fixture::at(&clock());
        fx.worker.recover().await.unwrap();
        // Prime 20 panes with an initial Working observation (which marks them woken once).
        for idx in 0..20 {
            let sid = format!("pane-{idx}");
            let obs = fx.bus.publish(reading(&sid, AgentControlState::Working));
            fx.worker.observe(&obs);
        }
        fx.worker.drain().await;
        // Reset counter after initial warmup.
        fx.worker.rows_reads.store(0, SeqCst);

        // 200 steady-state Working observations across 20 panes produce zero dirty sessions
        // and must trigger ZERO disk reads in drain() or next_timer().
        for round in 0..10 {
            for idx in 0..20 {
                let sid = format!("pane-{idx}");
                let mut draft = reading(&sid, AgentControlState::Working);
                draft.screen_revision = Some(format!("rev-{round}-{idx}"));
                let obs = fx.bus.publish(draft);
                fx.worker.observe(&obs);
                fx.worker.drain().await;
                assert!(fx.worker.next_timer().await.is_none());
            }
        }
        assert_eq!(
            fx.worker.rows_reads.load(SeqCst),
            0,
            "idle/non-dirty observations must not re-read companion state from disk"
        );

        // A dirty session with no queued rows reads the store once (not 3x) and leaves timer clean.
        fx.worker.poke("pane-0");
        fx.worker.drain().await;
        assert!(fx.worker.next_timer().await.is_none());
        assert_eq!(
            fx.worker.rows_reads.load(SeqCst),
            1,
            "non-mutating drain_sessions + next_timer should perform exactly 1 snapshot read"
        );
    }

    #[tokio::test]
    async fn next_timer_cache_tracks_earliest_at_ms_and_handles_expiry_without_underflow() {
        let now = Arc::new(AtomicU64::new(10_000));
        let mut fx = Fixture::at(&now);
        fx.read(AgentControlState::Idle);
        fx.worker.recover().await.unwrap();

        fx.worker
            .submit(send("r-later", SendMode::AtMs(20_000)), None)
            .await
            .unwrap();
        fx.worker.rows_reads.store(0, SeqCst);
        assert!(fx.worker.next_timer().await.is_some());
        assert_eq!(
            fx.worker.rows_reads.load(SeqCst),
            0,
            "next_timer should use cached deadline after submit"
        );
        assert_eq!(fx.worker.state.lock().next_timer_ms, Some(20_000));

        // Submit an earlier AtMs send: cached deadline must move earlier.
        fx.worker
            .submit(send("r-earlier", SendMode::AtMs(15_000)), None)
            .await
            .unwrap();
        assert_eq!(fx.worker.state.lock().next_timer_ms, Some(15_000));

        // Advance clock past the earlier deadline: next_timer must not underflow, and draining
        // delivers r-earlier while advancing cached deadline to 20_000.
        now.store(16_000, SeqCst);
        assert!(fx.worker.next_timer().await.is_some());
        fx.worker.poke(SESSION);
        fx.worker.drain().await;
        assert_eq!(fx.deliveries(), vec!["r-earlier".to_string()]);
        assert_eq!(fx.worker.state.lock().next_timer_ms, Some(20_000));
    }

    #[tokio::test]
    #[ignore = "10WH benchmark"]
    async fn bench_send_queue_next_timer_idle_storm() {
        let now = clock();
        let fx = Fixture::at(&now);
        // Seed 50 completed/historical rows so companion state file is non-trivial.
        fx.read(AgentControlState::Idle);
        for i in 0..50 {
            let mut p = send(&format!("hist-{i}"), SendMode::AfterTurn);
            p.text = "x".repeat(256);
            fx.worker.submit(p, None).await.unwrap();
        }
        fx.worker.recover().await.unwrap();
        for idx in 0..50 {
            let sid = format!("bench-pane-{idx}");
            let obs = fx.bus.publish(reading(&sid, AgentControlState::Working));
            fx.worker.observe(&obs);
        }
        fx.worker.drain().await;
        fx.worker.rows_reads.store(0, SeqCst);

        let started = std::time::Instant::now();
        for tick in 0..2_000usize {
            let sid = format!("bench-pane-{}", tick % 50);
            let mut draft = reading(&sid, AgentControlState::Working);
            draft.screen_revision = Some(format!("rev-{tick}"));
            let obs = fx.bus.publish(draft);
            fx.worker.observe(&obs);
            fx.worker.drain().await;
            let _ = fx.worker.next_timer().await;
        }
        let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
        let disk_reads = fx.worker.rows_reads.load(SeqCst);
        println!(
            "10WH_BENCH send_queue_next_timer_2000_ticks elapsed_ms={elapsed_ms:.3} disk_reads={disk_reads}"
        );
        assert_eq!(disk_reads, 0);
    }

    /// LiveA2: an agent that takes 25 s (or 90 s) to start names its conversation only once it
    /// runs. The message waits through the whole start, then up to the bound for the name, and
    /// is typed once; a ready agent that never names it gets CONVERSATION_IDENTITY_UNKNOWN.
    #[tokio::test(start_paused = true)]
    async fn a_slow_start_holds_a_message_for_its_conversation_name_then_types_it_once() {
        for start_ms in [25_000_u64, 90_000] {
            let now = clock();
            let mut fx = Fixture::at(&now);
            *fx.fake.occupant.lock() = delivery::PaneOccupant::Agent {
                registry: "omo".into(),
                reported: false,
            };
            fx.read(AgentControlState::Idle);
            let mut payload = send("slow", SendMode::AfterTurn);
            payload.expected_conversation_id = Some("conv-A".into());
            fx.worker.submit(payload, None).await.unwrap();
            fx.worker
                .drain_sessions([SESSION.to_string()].into_iter().collect())
                .await;
            assert_eq!(
                fx.row("slow").status,
                SendStatus::Queued {
                    reason: QueueReason::AgentBooting
                },
                "held while the agent starts"
            );
            now.fetch_add(start_ms, SeqCst);
            tokio::time::advance(Duration::from_millis(start_ms)).await;
            fx.read(AgentControlState::Idle);
            // The agent's screen stays quiet after its idle reading: it is up.
            tokio::time::advance(delivery::UNVERIFIED_BOOT_QUIET * 2).await;
            fx.worker
                .drain_sessions([SESSION.to_string()].into_iter().collect())
                .await;
            assert!(
                fx.deliveries().is_empty(),
                "ready, but its conversation is not named yet"
            );
            assert!(matches!(fx.row("slow").status, SendStatus::Queued { .. }));
            now.fetch_add(5_000, SeqCst);
            tokio::time::advance(Duration::from_secs(5)).await;
            fx.bus.set_provider_session_id(SESSION, Some("conv-A"));
            fx.read(AgentControlState::Idle);
            // The agent's screen stays quiet after its idle reading: it is up.
            tokio::time::advance(delivery::UNVERIFIED_BOOT_QUIET * 2).await;
            fx.worker
                .drain_sessions([SESSION.to_string()].into_iter().collect())
                .await;
            assert_eq!(fx.deliveries(), ["slow"], "start {start_ms} ms");
            fx.worker
                .drain_sessions([SESSION.to_string()].into_iter().collect())
                .await;
            assert!(fx.deliveries().is_empty(), "typed once");
        }

        let now = clock();
        let mut fx = Fixture::at(&now);
        fx.read(AgentControlState::Idle);
        let mut payload = send("never", SendMode::AfterTurn);
        payload.expected_conversation_id = Some("conv-A".into());
        fx.worker.submit(payload, None).await.unwrap();
        fx.worker
            .drain_sessions([SESSION.to_string()].into_iter().collect())
            .await;
        fx.read(AgentControlState::Idle);
        fx.worker
            .drain_sessions([SESSION.to_string()].into_iter().collect())
            .await;
        assert!(matches!(fx.row("never").status, SendStatus::Queued { .. }));
        now.fetch_add(delivery::REDERIVE_BOUND.as_millis() as u64, SeqCst);
        tokio::time::advance(delivery::REDERIVE_BOUND).await;
        fx.worker
            .drain_sessions([SESSION.to_string()].into_iter().collect())
            .await;
        assert!(fx.deliveries().is_empty());
        assert!(
            matches!(&fx.row("never").status, SendStatus::Failed { code, .. } if code == crate::CONVERSATION_IDENTITY_UNKNOWN_CODE),
            "the sender is told: {:?}",
            fx.row("never").status
        );
    }

    /// A message sent while a real turn runs for 10 min into an agent whose transcript cannot be
    /// read (its screen keeps changing) waits for the turn's end and is typed once; it is not
    /// failed at the bound.
    #[tokio::test(start_paused = true)]
    async fn a_long_turn_with_an_unreadable_transcript_holds_the_message_until_it_ends() {
        let now = clock();
        let mut fx = Fixture::at(&now);
        // No transcript; the gateway reads the screen: it keeps changing, a running turn.
        *fx.fake.rederived.lock() = Some(delivery::Rederived::Held);
        fx.read(AgentControlState::Working);
        fx.worker
            .submit(send("long", SendMode::AfterTurn), None)
            .await
            .unwrap();
        fx.worker.drain().await;
        for _ in 0..30 {
            now.fetch_add(20_000, SeqCst);
            tokio::time::advance(Duration::from_secs(20)).await;
            fx.worker.drain().await;
        }
        assert!(fx.deliveries().is_empty());
        assert_eq!(
            fx.row("long").status,
            SendStatus::Queued {
                reason: QueueReason::AgentBusy
            },
            "a running turn holds it, transcript or not"
        );
        fx.read(AgentControlState::Idle);
        fx.worker.drain().await;
        assert_eq!(fx.deliveries(), ["long"]);
        fx.worker.drain().await;
        assert!(fx.deliveries().is_empty(), "typed once");
    }

    fn chat(request_id: &str, text: &str) -> ChatSend {
        ChatSend {
            request_id: request_id.into(),
            session_id: SESSION.into(),
            text: text.into(),
            expected_conversation_id: None,
            registry_id: None,
            attachment_ids: Vec::new(),
            staged_dirs: Vec::new(),
            unconfirmed: false,
            agent_mark: None,
        }
    }

    #[test]
    fn chat_messages_keep_their_order_and_a_repeated_request_id_adds_nothing() {
        let fx = Fixture::at(&clock());
        let queue = fx.worker.store();
        for id in ["c-2", "c-1"] {
            queue.enqueue_chat(chat(id, id), None, 10).unwrap();
        }
        // The same message again adds nothing; the same id with other words is another message.
        let again = queue.enqueue_chat(chat("c-2", "c-2"), None, 99).unwrap();
        assert_eq!(again.created_at_ms, 10);
        assert!(matches!(
            queue.enqueue_chat(chat("c-2", "other words"), None, 99),
            Err(SendQueueError::RequestConflict)
        ));
        let ids: Vec<String> = queue
            .rows()
            .unwrap()
            .into_iter()
            .map(|row| row.request_id)
            .collect();
        assert_eq!(ids, ["c-2", "c-1"]);
    }

    #[test]
    fn a_waiting_row_is_edited_and_removed_only_by_its_own_pane() {
        let fx = Fixture::at(&clock());
        let queue = fx.worker.store();
        queue.enqueue_chat(chat("c-1", "first"), None, 10).unwrap();
        assert!(queue
            .edit_text("another-pane", "c-1", "stolen", Vec::new(), 11)
            .unwrap()
            .is_none());
        queue
            .edit_text(SESSION, "c-1", "second", Vec::new(), 11)
            .unwrap()
            .unwrap();
        assert_eq!(fx.row("c-1").text, "second");
        assert!(queue.cancel("another-pane", "c-1", 12).unwrap().is_none());
        queue.cancel(SESSION, "c-1", 12).unwrap().unwrap();
        assert_eq!(fx.row("c-1").status, SendStatus::Cancelled);
    }

    #[tokio::test]
    async fn an_unconfirmed_chat_row_is_never_typed_and_holds_later_ones_until_retried() {
        let mut fx = Fixture::at(&clock());
        let queue = fx.worker.store().clone();
        let mut held = chat("c-old", "maybe typed");
        held.unconfirmed = true;
        queue.enqueue_chat(held, None, 10).unwrap();
        queue
            .enqueue_chat(chat("c-next", "after it"), None, 11)
            .unwrap();
        fx.read(AgentControlState::Idle);
        fx.worker
            .drain_sessions([SESSION.to_string()].into_iter().collect())
            .await;
        assert!(fx.deliveries().is_empty());

        queue
            .retry_unknown(SESSION, "c-old", "c-retry", 12)
            .unwrap()
            .unwrap();
        fx.worker
            .drain_sessions([SESSION.to_string()].into_iter().collect())
            .await;
        assert_eq!(fx.deliveries(), ["c-retry"]);
        assert_eq!(fx.row("c-old").status, SendStatus::Cancelled);
    }

    #[tokio::test]
    async fn an_unknown_row_holds_every_row_of_its_pane_send_now_included() {
        let mut fx = Fixture::at(&clock());
        let queue = fx.worker.store().clone();
        let mut held = chat("c-old", "maybe typed");
        held.unconfirmed = true;
        queue.enqueue_chat(held, None, 10).unwrap();
        queue
            .enqueue_chat(chat("c-now", "urgent"), None, 11)
            .unwrap();
        queue.send_now(SESSION, "c-now", 12).unwrap().unwrap();
        fx.read(AgentControlState::Working);
        fx.worker
            .submit(send("r-scheduled", SendMode::AfterTurn), None)
            .await
            .unwrap();
        fx.read(AgentControlState::Idle);
        fx.worker
            .drain_sessions([SESSION.to_string()].into_iter().collect())
            .await;
        assert!(fx.deliveries().is_empty());
        assert!(matches!(fx.row("c-now").status, SendStatus::Queued { .. }));
        assert!(matches!(
            fx.row("r-scheduled").status,
            SendStatus::Queued { .. }
        ));
        // Resolving it releases the queue, "Send now" first.
        queue.resolve_unknown("c-old", 13).unwrap().unwrap();
        fx.worker
            .drain_sessions([SESSION.to_string()].into_iter().collect())
            .await;
        assert_eq!(fx.deliveries(), ["c-now"]);
    }

    #[tokio::test]
    async fn a_row_being_typed_when_its_pane_exits_becomes_unknown() {
        let fx = Fixture::at(&clock());
        let queue = fx.worker.store().clone();
        queue.enqueue_chat(chat("c-1", "typing"), None, 10).unwrap();
        queue
            .enqueue_chat(chat("c-2", "waiting"), None, 11)
            .unwrap();
        queue.begin_dispatch("c-1", 12).unwrap().unwrap();
        fx.fake.alive.store(false, SeqCst);
        fx.worker
            .drain_sessions([SESSION.to_string()].into_iter().collect())
            .await;
        assert!(matches!(fx.row("c-1").status, SendStatus::Unknown { .. }));
        assert!(matches!(fx.row("c-2").status, SendStatus::Failed { .. }));
    }

    #[tokio::test]
    async fn a_dispatch_dropped_mid_way_becomes_unknown_and_holds_the_queue() {
        let mut fx = Fixture::at(&clock());
        let queue = fx.worker.store().clone();
        queue.enqueue_chat(chat("c-1", "typing"), None, 10).unwrap();
        queue.enqueue_chat(chat("c-2", "after"), None, 11).unwrap();
        queue.begin_dispatch("c-1", 12).unwrap().unwrap();
        fx.read(AgentControlState::Idle);
        for _ in 0..2 {
            fx.worker
                .drain_sessions([SESSION.to_string()].into_iter().collect())
                .await;
        }
        assert!(matches!(fx.row("c-1").status, SendStatus::Unknown { .. }));
        assert!(fx.deliveries().is_empty());
    }

    #[tokio::test]
    async fn drain_refuses_a_pane_whose_agent_returned_to_shell() {
        let mut fx = Fixture::at(&clock());
        let queue = fx.worker.store().clone();
        queue.enqueue_chat(chat("c-1", "hello"), None, 10).unwrap();
        *fx.fake.occupant.lock() = delivery::PaneOccupant::Shell;
        fx.read(AgentControlState::Idle);
        fx.worker
            .drain_sessions([SESSION.to_string()].into_iter().collect())
            .await;
        assert!(fx.deliveries().is_empty());
        assert_eq!(
            fx.row("c-1").status,
            SendStatus::Queued {
                reason: QueueReason::NoAgent
            }
        );
    }

    #[tokio::test]
    async fn immediate_send_waits_for_the_typing_gate() {
        let mut fx = Fixture::at(&clock());
        let queue = fx.worker.store().clone();
        queue.enqueue_chat(chat("c-1", "now"), None, 10).unwrap();
        queue.send_now(SESSION, "c-1", 11).unwrap().unwrap();
        // "Send now" may type while the agent works, never over an open prompt.
        let mut blocked = reading(SESSION, AgentControlState::Blocked);
        blocked.prompt_id = Some("permission".into());
        let observation = fx.bus.publish(blocked);
        fx.worker.observe(&observation);
        fx.worker
            .drain_sessions([SESSION.to_string()].into_iter().collect())
            .await;
        assert!(fx.deliveries().is_empty());
        assert_eq!(
            fx.row("c-1").status,
            SendStatus::Queued {
                reason: QueueReason::PromptOpen
            }
        );
        fx.read(AgentControlState::Working);
        fx.worker
            .drain_sessions([SESSION.to_string()].into_iter().collect())
            .await;
        assert_eq!(fx.deliveries(), ["c-1"]);
    }

    /// D13: the interrupt key goes only to an agent that can take it, and the message after it
    /// only into the pane once that agent reads idle.
    #[tokio::test]
    async fn an_interrupt_row_never_keys_a_shell_or_an_open_prompt() {
        let mut fx = Fixture::at(&clock());
        let mut blocked = reading(SESSION, AgentControlState::Blocked);
        blocked.prompt_id = Some("permission".into());
        let observation = fx.bus.publish(blocked);
        fx.worker.observe(&observation);
        let row = fx
            .worker
            .submit(send("r-int", SendMode::Interrupt), None)
            .await
            .unwrap();
        assert_eq!(fx.fake.interrupts.load(SeqCst), 0);
        assert!(row.interrupt_dispatched_at_ms.is_none());
        assert_eq!(
            row.status,
            SendStatus::Queued {
                reason: QueueReason::PromptOpen
            }
        );

        // The prompt closes and the same agent works on: now the key may go.
        fx.read(AgentControlState::Working);
        fx.worker.drain().await;
        assert_eq!(fx.fake.interrupts.load(SeqCst), 1);
        assert_eq!(fx.deliveries(), ["r-int"]);

        // A pane whose agent returned to its shell gets no interrupt key at all. (An agent that
        // starts there afterwards is a new run, which a row queued for the old one never reaches.)
        let mut fx = Fixture::at(&clock());
        *fx.fake.occupant.lock() = delivery::PaneOccupant::Shell;
        fx.read(AgentControlState::Working);
        fx.worker
            .submit(send("r-shell", SendMode::Interrupt), None)
            .await
            .unwrap();
        fx.worker.drain().await;
        assert_eq!(fx.fake.interrupts.load(SeqCst), 0);
        assert!(fx.deliveries().is_empty());
    }

    #[tokio::test]
    async fn launch_prompt_waits_for_explicit_idle_after_boot() {
        let mut fx = Fixture::at(&clock());
        let queue = fx.worker.store().clone();
        // An agent without its own hook: only an idle reading after it arrived proves it booted.
        *fx.fake.occupant.lock() = delivery::PaneOccupant::Agent {
            registry: "omo".into(),
            reported: false,
        };
        fx.read(AgentControlState::Idle);
        queue
            .enqueue_chat(chat("c-1", "first prompt"), None, 10)
            .unwrap();
        fx.worker
            .drain_sessions([SESSION.to_string()].into_iter().collect())
            .await;
        assert!(fx.deliveries().is_empty());
        assert_eq!(
            fx.row("c-1").status,
            SendStatus::Queued {
                reason: QueueReason::AgentBooting
            }
        );
        fx.read(AgentControlState::Idle);
        fx.worker
            .drain_sessions([SESSION.to_string()].into_iter().collect())
            .await;
        assert_eq!(fx.deliveries(), ["c-1"]);
    }

    /// Row 6 of the sps-iv2 live run: the worker's task was queued while its agent started; the
    /// agent (no hook of its own) went idle and its quiet screen published no further reading, so
    /// the row stayed queued for good. The worker's own loop now judges it again once the screen
    /// stayed quiet. On b4dce5be4 nothing woke the loop and this times out.
    #[tokio::test]
    async fn a_prompt_held_for_a_quiet_booted_agent_is_delivered_without_another_reading() {
        let mut fx = Fixture::at(&clock());
        let queue = fx.worker.store().clone();
        *fx.fake.occupant.lock() = delivery::PaneOccupant::Agent {
            registry: "maho".into(),
            reported: false,
        };
        fx.read(AgentControlState::Idle);
        queue
            .enqueue_chat(chat("task", "the worker's task"), None, 10)
            .unwrap();
        fx.worker
            .drain_sessions([SESSION.to_string()].into_iter().collect())
            .await;
        assert_eq!(
            fx.row("task").status,
            SendStatus::Queued {
                reason: QueueReason::AgentBooting
            }
        );
        let running = tokio::spawn(Arc::clone(&fx.worker).run());
        let delivered =
            tokio::time::timeout(delivery::UNVERIFIED_BOOT_QUIET * 5, fx.delivered.recv()).await;
        running.abort();
        assert_eq!(
            delivered.expect("the task is typed once the screen stayed quiet"),
            Some("task".to_string())
        );
    }

    #[tokio::test]
    async fn late_bound_row_does_not_bind_to_a_conversation_started_after_enqueue() {
        let mut fx = Fixture::at(&clock());
        let queue = fx.worker.store().clone();
        fx.bus.note_agent(SESSION, true, true);
        let mut send = chat("c-1", "for the first agent");
        send.agent_mark = fx.bus.agent_mark(SESSION);
        queue.enqueue_chat(send, None, 10).unwrap();
        // The agent quits and another starts a new conversation in the same pane.
        fx.bus.agent_left(SESSION);
        fx.bus.note_agent(SESSION, true, true);
        fx.bus.set_provider_session_id(SESSION, Some("conv-new"));
        fx.read(AgentControlState::Idle);
        fx.worker
            .drain_sessions([SESSION.to_string()].into_iter().collect())
            .await;
        assert!(fx.deliveries().is_empty());
        let row = fx.row("c-1");
        assert_eq!(row.expected_conversation_id, None);
        assert_eq!(
            row.status,
            SendStatus::Queued {
                reason: QueueReason::ConversationChanged
            }
        );
    }

    /// I8: a row queued before a restart or handover is not held for the agent of the new run.
    #[tokio::test]
    async fn a_row_queued_by_an_earlier_daemon_run_is_not_held_for_a_new_agent() {
        let mut fx = Fixture::at(&clock());
        let queue = fx.worker.store().clone();
        let mut send = chat("c-1", "queued before the update");
        send.agent_mark = Some("earlier-run:1".into());
        queue.enqueue_chat(send, None, 10).unwrap();
        fx.bus.note_agent(SESSION, true, true);
        fx.read(AgentControlState::Idle);
        fx.worker
            .drain_sessions([SESSION.to_string()].into_iter().collect())
            .await;
        assert_eq!(fx.deliveries(), ["c-1"]);
    }

    #[test]
    fn a_retry_keeps_the_conversation_the_message_was_meant_for() {
        let fx = Fixture::at(&clock());
        let queue = fx.worker.store();
        let mut held = chat("c-old", "maybe typed");
        held.unconfirmed = true;
        held.expected_conversation_id = Some("conv-a".into());
        queue.enqueue_chat(held, None, 10).unwrap();
        let retried = queue
            .retry_unknown(SESSION, "c-old", "c-retry", 11)
            .unwrap()
            .unwrap();
        assert_eq!(retried.expected_conversation_id.as_deref(), Some("conv-a"));
    }

    #[tokio::test]
    async fn a_queued_image_reaches_the_agent_and_is_removed_after_its_turn() {
        let mut fx = Fixture::at(&clock());
        let staged = tempfile::tempdir().unwrap();
        let dir = staged.path().join("image");
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(dir.join("shot.png"), b"png").unwrap();
        let mut send = chat("c-image", "look at @shot.png");
        send.attachment_ids = vec!["image".into()];
        send.staged_dirs = vec![dir.clone()];
        // The client is gone after this: only the worker touches the row.
        fx.worker.store().enqueue_chat(send, None, 10).unwrap();
        fx.read(AgentControlState::Idle);
        fx.worker
            .drain_sessions([SESSION.to_string()].into_iter().collect())
            .await;
        assert_eq!(fx.deliveries(), ["c-image"]);
        assert!(
            dir.join("shot.png").exists(),
            "the agent still has to read it"
        );

        fx.read(AgentControlState::Working);
        fx.read(AgentControlState::Idle);
        fx.worker
            .drain_sessions([SESSION.to_string()].into_iter().collect())
            .await;
        assert!(!dir.exists());
        assert!(fx.row("c-image").staged_dirs.is_empty());
    }

    #[tokio::test]
    async fn a_chat_row_for_a_changed_conversation_fails_without_typing() {
        let mut fx = Fixture::at(&clock());
        let mut send = chat("c-conv", "for the old conversation");
        send.expected_conversation_id = Some("conv-A".into());
        fx.worker.store().enqueue_chat(send, None, 10).unwrap();
        fx.bus.set_provider_session_id(SESSION, Some("conv-B"));
        fx.read(AgentControlState::Idle);
        fx.worker
            .drain_sessions([SESSION.to_string()].into_iter().collect())
            .await;
        assert!(fx.deliveries().is_empty());
        assert!(matches!(fx.row("c-conv").status, SendStatus::Failed { .. }));
    }

    async fn drain(fx: &Fixture) {
        fx.worker
            .drain_sessions([SESSION.to_string()].into_iter().collect())
            .await;
    }

    fn staged_image(root: &std::path::Path) -> PathBuf {
        let dir = root.join("image");
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(dir.join("shot.png"), b"png").unwrap();
        dir
    }

    fn chat_with_image(request_id: &str, dir: &std::path::Path) -> ChatSend {
        let mut send = chat(request_id, "look at @shot.png");
        send.attachment_ids = vec!["image".into()];
        send.staged_dirs = vec![dir.to_path_buf()];
        send
    }

    #[tokio::test]
    async fn two_chat_rows_are_typed_one_per_idle_edge() {
        let mut fx = Fixture::at(&clock());
        let queue = fx.worker.store().clone();
        queue.enqueue_chat(chat("c-1", "one"), None, 10).unwrap();
        queue.enqueue_chat(chat("c-2", "two"), None, 11).unwrap();

        fx.read(AgentControlState::Idle);
        drain(&fx).await;
        assert_eq!(fx.deliveries(), ["c-1"]);

        fx.read(AgentControlState::Working);
        drain(&fx).await;
        assert!(fx.deliveries().is_empty());

        fx.read(AgentControlState::Idle);
        drain(&fx).await;
        assert_eq!(fx.deliveries(), ["c-2"]);
    }

    #[tokio::test]
    async fn a_restart_leaves_a_typing_chat_row_unconfirmed_and_holds_the_next() {
        let mut fx = Fixture::at(&clock());
        let queue = fx.worker.store().clone();
        queue.enqueue_chat(chat("c-1", "one"), None, 10).unwrap();
        queue.enqueue_chat(chat("c-2", "two"), None, 11).unwrap();
        queue.begin_dispatch("c-1", 12).unwrap().unwrap();

        fx.worker.recover().await.unwrap();
        fx.read(AgentControlState::Idle);
        drain(&fx).await;

        assert!(matches!(fx.row("c-1").status, SendStatus::Unknown { .. }));
        assert!(matches!(fx.row("c-2").status, SendStatus::Queued { .. }));
        assert!(fx.deliveries().is_empty());
    }

    #[tokio::test]
    async fn send_now_waits_while_a_prompt_is_open() {
        let mut fx = Fixture::at(&clock());
        let queue = fx.worker.store().clone();
        queue.enqueue_chat(chat("c-1", "one"), None, 10).unwrap();
        queue.send_now(SESSION, "c-1", 11).unwrap().unwrap();
        let mut prompted = reading(SESSION, AgentControlState::Blocked);
        prompted.prompt_id = Some("prompt-1".into());
        let observation = fx.bus.publish(prompted);
        fx.worker.observe(&observation);
        drain(&fx).await;

        assert!(fx.deliveries().is_empty());
        assert!(matches!(
            fx.row("c-1").status,
            SendStatus::Queued {
                reason: QueueReason::PromptOpen
            }
        ));

        fx.read(AgentControlState::Working);
        drain(&fx).await;
        assert_eq!(fx.deliveries(), ["c-1"]);
    }

    #[tokio::test]
    async fn a_pane_exit_fails_waiting_rows_and_removes_every_rows_files() {
        let mut fx = Fixture::at(&clock());
        let queue = fx.worker.store().clone();
        let staged = tempfile::tempdir().unwrap();
        let dir = staged_image(staged.path());
        let mut unconfirmed = chat_with_image("c-old", &dir);
        unconfirmed.unconfirmed = true;
        queue.enqueue_chat(unconfirmed, None, 10).unwrap();
        queue
            .enqueue_chat(chat("c-next", "after it"), None, 11)
            .unwrap();

        fx.fake.alive.store(false, SeqCst);
        fx.worker.session_exited(SESSION);
        drain(&fx).await;

        assert!(!dir.exists());
        assert!(matches!(fx.row("c-old").status, SendStatus::Unknown { .. }));
        assert!(matches!(fx.row("c-next").status, SendStatus::Failed { .. }));
        assert!(fx.deliveries().is_empty());
    }

    #[test]
    fn a_file_two_rows_mention_stays_until_neither_needs_it() {
        let fx = Fixture::at(&clock());
        let queue = fx.worker.store().clone();
        let staged = tempfile::tempdir().unwrap();
        let dir = staged_image(staged.path());
        queue
            .enqueue_chat(chat_with_image("c-1", &dir), None, 10)
            .unwrap();
        queue
            .enqueue_chat(chat_with_image("c-2", &dir), None, 11)
            .unwrap();

        queue.cancel(SESSION, "c-1", 12).unwrap().unwrap();
        queue.release_files("c-1", 13).unwrap();
        assert!(dir.exists());

        queue.cancel(SESSION, "c-2", 14).unwrap().unwrap();
        queue.release_files("c-2", 15).unwrap();
        assert!(!dir.exists());
    }

    #[tokio::test]
    async fn an_unguarded_row_binds_to_the_first_conversation_and_waits_out_another() {
        let mut fx = Fixture::at(&clock());
        let queue = fx.worker.store().clone();
        queue.enqueue_chat(chat("c-1", "one"), None, 10).unwrap();
        fx.bus.set_provider_session_id(SESSION, Some("conv-A"));
        fx.read(AgentControlState::Working);
        drain(&fx).await;
        assert_eq!(
            fx.row("c-1").expected_conversation_id.as_deref(),
            Some("conv-A")
        );

        fx.bus.set_provider_session_id(SESSION, Some("conv-B"));
        fx.read(AgentControlState::Idle);
        drain(&fx).await;
        assert!(fx.deliveries().is_empty());
        assert!(matches!(
            fx.row("c-1").status,
            SendStatus::Queued {
                reason: QueueReason::ConversationChanged
            }
        ));

        fx.bus.set_provider_session_id(SESSION, Some("conv-A"));
        fx.read(AgentControlState::Idle);
        drain(&fx).await;
        assert_eq!(fx.deliveries(), ["c-1"]);
    }

    #[test]
    fn an_ordinary_row_is_written_without_the_chat_fields() {
        let fx = Fixture::at(&clock());
        fx.worker
            .store()
            .enqueue(&send("r-1", SendMode::AfterTurn), None, 0, 10)
            .unwrap();
        let written = serde_json::to_value(fx.row("r-1")).unwrap();
        for field in [
            "chat",
            "immediate",
            "lateBound",
            "attachmentIds",
            "stagedDirs",
        ] {
            assert!(written.get(field).is_none(), "{field}");
        }
    }

    #[test]
    fn auto_resume_enqueue_is_idempotent_and_cancelled_by_human_input() {
        let fx = Fixture::at(&clock());
        let queue = fx.worker.store().clone();
        let fence = crate::fence::HumanInputFence::capture(&fx.bus, SESSION);
        let req_id = format!("auto-resume:{SESSION}:1000:{}", fence.paused_at_seq);

        let first = queue
            .enqueue_auto_resume(
                &fx.bus,
                &fence,
                req_id.clone(),
                "Continue where you left off.".into(),
                0,
                20,
            )
            .unwrap();
        let row1 = match first {
            AutoResumeEnqueueResult::Enqueued(row) => row,
            AutoResumeEnqueueResult::CancelledByHumanInput { .. } => {
                panic!("expected enqueue to succeed when no human input occurred")
            }
        };
        // Replaying the same pause epoch's request_id returns the exact same row.
        let second = queue
            .enqueue_auto_resume(
                &fx.bus,
                &fence,
                req_id.clone(),
                "Continue where you left off.".into(),
                0,
                21,
            )
            .unwrap();
        assert!(matches!(
            second,
            AutoResumeEnqueueResult::Enqueued(ref row) if row.request_id == row1.request_id
        ));

        // Once the user types in the pane, a fresh auto-resume epoch under the old fence cancels.
        fx.bus.note_input(SESSION, None);
        let cancelled = queue
            .enqueue_auto_resume(
                &fx.bus,
                &fence,
                format!("auto-resume:{SESSION}:2000:{}", fence.paused_at_seq),
                "Continue where you left off.".into(),
                0,
                30,
            )
            .unwrap();
        assert!(matches!(
            cancelled,
            AutoResumeEnqueueResult::CancelledByHumanInput {
                ref session_id,
                paused_at_seq,
            } if session_id == SESSION && paused_at_seq == fence.paused_at_seq
        ));
    }
}
