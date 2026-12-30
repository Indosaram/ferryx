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
        }
    }

    /// The hold a draft-gate refusal names (`RefusalCode::wire_code`), if it names one.
    fn of_draft_refusal(code: &str) -> Option<Self> {
        match code {
            "HUMAN_DRAFT_PRESENT" => Some(Self::HumanDraftPresent),
            "HUMAN_DRAFT_UNKNOWN" => Some(Self::HumanDraftUnknown),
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
        SendMode::AtMs(_) | SendMode::Interrupt | SendMode::AfterTurn => QueueReason::AgentBusy,
    }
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
        } = payload;
        if request_id.trim().is_empty()
            || request_id.len() > 200
            || session_id.trim().is_empty()
            || text.trim().is_empty()
            || text.contains('\0')
            || text.len() > TEXT_MAX_BYTES
        {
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
                SendMode::Interrupt | SendMode::AfterTurn | SendMode::NextWake => None,
            },
            next_wake_epoch: (*mode == SendMode::NextWake).then_some(wake_epoch),
            attempts: 0,
            last_reason: None,
            interrupt_dispatched_at_ms: None,
            submitted_by_device_id,
            expected_conversation_id,
        };
        let row = self.store.update(now_ms, |state| {
            if let Some(slot) = state
                .pending_sends
                .get(&format!("{ROW_PREFIX}{request_id}"))
            {
                let held = decode(slot)?;
                let same = held.session_id == row.session_id
                    && held.text == row.text
                    && held.mode == row.mode
                    && held.submitted_by_device_id == row.submitted_by_device_id
                    && held.expected_conversation_id == row.expected_conversation_id;
                return Ok(same.then_some(held));
            }
            save(state, &row, now_ms)?;
            Ok(Some(row))
        })?;
        row.ok_or(SendQueueError::RequestConflict)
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

    /// Fails every queued row of a pane that is gone. Returns the rows it failed.
    pub fn fail_session(
        &self,
        session_id: &str,
        now_ms: u64,
    ) -> Result<Vec<QueuedSend>, SendQueueError> {
        Ok(self.store.update(now_ms, |state| {
            let mut failed = Vec::new();
            for mut row in rows_of(state)? {
                if row.session_id == session_id && matches!(row.status, SendStatus::Queued { .. }) {
                    row.status = SendStatus::Failed {
                        code: SESSION_EXITED.into(),
                        message: "the pane exited before the send was typed".into(),
                    };
                    save(state, &row, now_ms)?;
                    failed.push(row);
                }
            }
            Ok(failed)
        })?)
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
    /// A queued send that the host accepted and then failed for good; clients roll it back.
    fn mutation_failed(&self, event: MutationFailedEvent);
    /// Optional fallback lookup for the session's active `provider_session_id` when the
    /// `AgentEventBus` has not yet recorded one.
    fn provider_session_id(&self, _session_id: &str) -> Option<String> {
        None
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

    /// The pane is gone; its queued rows fail on the next drain.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn session_exited(&self, session_id: &str) {
        self.poke(session_id);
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
        let mut state = self.state.lock();
        let session = observation.session_id.clone();
        let previous = state.last_state.insert(session.clone(), observation.state);
        // A pane read for the first time, or back from unknown, woke.
        if observation.state != AgentControlState::Unknown
            && matches!(previous, None | Some(AgentControlState::Unknown))
        {
            state.wakes.insert(session.clone(), now);
            state.dirty.insert(session.clone());
        }
        let idle = observation.state == AgentControlState::Idle && observation.prompt_id.is_none();
        if idle && previous != Some(AgentControlState::Idle) {
            state.mail_scan.insert(session.clone());
            state.dirty.insert(session.clone());
        }
        // Any idle reading may be the one that covers the pane's newest input; an unknown one
        // may be an exit. Only a pane with queued rows is drained for them.
        if (idle || observation.state == AgentControlState::Unknown)
            && state.pending.contains(&session)
        {
            state.dirty.insert(session);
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
            .filter(|row| matches!(row.status, SendStatus::Queued { .. }))
            .map(|row| row.session_id.clone())
            .collect();
        let next_timer_ms = rows.iter().filter_map(|row| timer_of(row, now)).min();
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
                .filter(|row| !row.status.is_terminal())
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
        self.blocking(move |queue| queue.enqueue(&payload, submitted_by_device_id, epoch, now))
            .await?;
        self.drain_sessions([session_id].into_iter().collect())
            .await;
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
        for row in rows.iter().filter(|row| !row.status.is_terminal()) {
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
        (!delivery::pane_ready(&self.bus, &row.session_id)).then_some(QueueReason::AgentBusy)
    }

    async fn drain_session(
        &self,
        session_id: &str,
        rows: &[QueuedSend],
    ) -> std::result::Result<(), SendQueueError> {
        // A row already in flight finishes before the next one is looked at.
        if rows
            .iter()
            .any(|row| matches!(row.status, SendStatus::Dispatching { .. }))
        {
            return Ok(());
        }
        let Some(row) = rows
            .iter()
            .find(|row| matches!(row.status, SendStatus::Queued { .. }))
        else {
            return Ok(());
        };
        if !self.dispatcher.alive(session_id.to_string()).await {
            let now = self.now();
            let session = session_id.to_string();
            for failed in self
                .blocking(move |queue| queue.fail_session(&session, now))
                .await?
            {
                self.report_failed(&failed);
            }
            return Ok(());
        }
        let now = self.now();
        if let Some(reason) = self.hold_reason(row, now) {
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
                let id = row.request_id.clone();
                if self
                    .blocking(move |queue| queue.begin_dispatch(&id, now))
                    .await?
                    .is_some()
                {
                    let id = row.request_id.clone();
                    let outcome = DispatchOutcome::Refused {
                        code: guard_err.code().to_string(),
                        message: guard_err.message(),
                    };
                    if let Some(finished) = self
                        .blocking(move |queue| queue.finish(&id, outcome, now))
                        .await?
                    {
                        if matches!(finished.status, SendStatus::Failed { .. }) {
                            self.report_failed(&finished);
                        }
                    }
                }
                return Ok(());
            }
        }
        if row.mode == SendMode::Interrupt && row.interrupt_dispatched_at_ms.is_none() {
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
                (!delivery::pane_ready(&self.bus, session_id)).then_some(QueueReason::AgentBusy)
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

    /// The earliest scheduled row, as a timer deadline.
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
        failed: Mutex<Vec<MutationFailedEvent>>,
    }

    impl SendDispatcher for Fake {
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
                failed: Mutex::new(Vec::new()),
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
}
