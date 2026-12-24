//! Durable ask records. Synchronous methods must run on a blocking worker.
//!
//! The step-57 companion schema has no extensible metadata field. Its `answer` slot stores
//! a versioned JSON item (including unanswered items); outer fields remain prune-compatible.
//! No secret plaintext is accepted and no payload-bearing type implements Debug.
use super::pending_input::same_attempt;
pub use super::pending_input::RecordClaim as Claim;
use crate::remote::companion_state::{
    CompanionState, CompanionStateError, CompanionStateStore, InboxRecord,
};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{collections::BTreeMap, sync::Arc, time::Duration};
use tokio::sync::{oneshot, watch};

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum InboxKind {
    Question,
    SecretRequest {
        secret_name: String,
        ephemeral_pubkey_b64: String,
        machine_attach_pubkey_b64: String,
    },
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SealedSecretEnvelope {
    pub version: u8,
    pub sender_ephemeral_pubkey_b64: String,
    pub nonce_b64: String,
    pub ciphertext_b64: String,
    pub aad_sha256: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DeliveryChannel {
    BlockingCliStdout,
    IdleMailbox,
    SecretCliOnly,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum InboxStatus {
    Open,
    Answered,
    Cancelled,
    Replaced { by_item_id: String },
    ExpiredCallerGone,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InboxAnswerRecord {
    pub request_id: String,
    pub answer_digest: String,
    pub answer: Option<String>,
    pub sealed_payload: Option<SealedSecretEnvelope>,
    pub answered_at_ms: u64,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InboxItem {
    pub item_id: String,
    pub session_id: String,
    pub request_ids: Vec<String>,
    pub kind: InboxKind,
    pub question: String,
    pub options: Vec<String>,
    pub blocking: bool,
    pub replace_key: Option<String>,
    pub content_digest: String,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
    pub status: InboxStatus,
    pub mail_key: Option<String>,
    pub delivery_channel: Option<DeliveryChannel>,
    pub answer_record: Option<InboxAnswerRecord>,
    pub caller_detached: bool,
    pub repeat_count: u64,
    pub last_repeated_at_ms: Option<u64>,
}

#[derive(Clone)]
pub struct OpenAskRequest {
    pub request_id: String,
    pub session_id: String,
    pub kind: InboxKind,
    pub question: String,
    pub options: Vec<String>,
    pub blocking: bool,
    pub replace_key: Option<String>,
}

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AnswerPayload {
    pub answer: Option<String>,
    pub sealed_payload: Option<SealedSecretEnvelope>,
}

#[derive(Debug, thiserror::Error)]
pub enum InboxError {
    #[error("INVALID_REQUEST")]
    InvalidRequest,
    #[error("AAD_MISMATCH")]
    AadMismatch,
    #[error("SECRET_MAIL_FORBIDDEN")]
    SecretMailForbidden,
    #[error("NOT_FOUND")]
    NotFound,
    #[error("ALREADY_ANSWERED")]
    AlreadyAnswered,
    #[error("DELIVERY_CHANNEL_CLAIMED")]
    DeliveryChannelClaimed,
    #[error("CANCELLED")]
    Cancelled,
    #[error("REPLACED: {by_item_id}")]
    Replaced { by_item_id: String },
    #[error("EXPIRED_CALLER_GONE")]
    ExpiredCallerGone,
    #[error("TIMEOUT")]
    Timeout,
    #[error(transparent)]
    Store(#[from] CompanionStateError),
    #[error("INBOX_WORKER_FAILED")]
    WorkerFailed,
}

pub fn canonical_secret_aad(
    machine_attach_pubkey: &[u8; 32],
    item_id: &str,
    secret_name: &str,
) -> Vec<u8> {
    let mut aad = b"ferryx-secret-v1\0".to_vec();
    aad.extend_from_slice(machine_attach_pubkey);
    for value in [item_id, secret_name] {
        aad.extend_from_slice(&(value.len() as u32).to_be_bytes());
        aad.extend_from_slice(value.as_bytes());
    }
    aad
}

fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

const ITEM_PREFIX: &str = "inbox-v1:";

fn decode(row: &InboxRecord) -> Result<InboxItem, CompanionStateError> {
    serde_json::from_str(row.answer.as_deref().ok_or(CompanionStateError::Corrupt)?)
        .map_err(|_| CompanionStateError::Corrupt)
}

fn save(state: &mut CompanionState, item: &InboxItem) -> Result<(), CompanionStateError> {
    let answer = serde_json::to_string(item).map_err(|_| CompanionStateError::Corrupt)?;
    let revision = state
        .inbox_items
        .get(&item.item_id)
        .map_or(1, |row| row.revision.saturating_add(1));
    state.inbox_items.insert(
        item.item_id.clone(),
        InboxRecord {
            session_id: item.session_id.clone(),
            question: item.question.clone(),
            opened_at_ms: item.created_at_ms,
            resolved_at_ms: (item.status != InboxStatus::Open).then_some(item.updated_at_ms),
            answer: Some(answer),
            outcome_unknown: false,
            revision,
        },
    );
    Ok(())
}

/// Clone this handle for all workers of one daemon so waiters share the same watch registry.
#[derive(Clone)]
pub struct InboxStore {
    store: Arc<CompanionStateStore>,
    signals: Arc<parking_lot::Mutex<BTreeMap<String, watch::Sender<()>>>>,
}

impl InboxStore {
    pub fn new(store: Arc<CompanionStateStore>) -> Self {
        Self {
            store,
            signals: Arc::new(parking_lot::Mutex::new(BTreeMap::new())),
        }
    }

    pub(crate) fn subscribe(&self, item_id: &str) -> watch::Receiver<()> {
        self.signals
            .lock()
            .entry(item_id.into())
            .or_insert_with(|| watch::channel(()).0)
            .subscribe()
    }

    fn notify(&self, item_id: &str) {
        if let Some(sender) = self.signals.lock().get(item_id) {
            sender.send_replace(());
        }
    }

    pub fn get(&self, item_id: &str) -> Result<InboxItem, InboxError> {
        let state = self.store.snapshot()?;
        decode(state.inbox_items.get(item_id).ok_or(InboxError::NotFound)?).map_err(Into::into)
    }

    pub fn open_ask(&self, mut req: OpenAskRequest, now_ms: u64) -> Result<InboxItem, InboxError> {
        if req.session_id.trim().is_empty()
            || req.request_id.is_empty()
            || req.request_id.len() > 200
            || req.question.chars().count() > 4000
            || req.options.len() > 12
            || req.options.iter().any(|o| o.chars().count() > 200)
        {
            return Err(InboxError::InvalidRequest);
        }
        if let InboxKind::SecretRequest {
            secret_name,
            ephemeral_pubkey_b64,
            machine_attach_pubkey_b64,
        } = &req.kind
        {
            if secret_name.is_empty()
                || secret_name.len() > 200
                || !req.blocking
                || !valid_b64_len(ephemeral_pubkey_b64, 32)
                || !valid_b64_len(machine_attach_pubkey_b64, 32)
            {
                return Err(InboxError::InvalidRequest);
            }
        }
        req.options = req.options.iter().map(|o| o.trim().to_owned()).collect();
        let content = serde_json::to_vec(&(&req.kind, &req.question, &req.options))
            .map_err(|_| InboxError::InvalidRequest)?;
        let content_digest = digest(&content);
        let item_id = format!("{ITEM_PREFIX}{}", digest(req.request_id.as_bytes()));
        let (item, replaced) = self.store.update(now_ms, |state| {
            let mut items = state
                .inbox_items
                .iter()
                .filter(|(id, _)| id.starts_with(ITEM_PREFIX))
                .map(|(_, row)| decode(row))
                .collect::<Result<Vec<_>, _>>()?;
            if let Some(item) = items
                .iter()
                .find(|item| item.request_ids.contains(&req.request_id))
            {
                return Ok((item.clone(), None));
            }
            if req.replace_key.is_none() {
                if let Some(item) = items.iter_mut().find(|item| {
                    item.status == InboxStatus::Open
                        && item.session_id == req.session_id
                        && item.content_digest == content_digest
                        && item.answer_record.is_none()
                }) {
                    item.repeat_count = item.repeat_count.saturating_add(1);
                    item.last_repeated_at_ms = Some(now_ms);
                    item.updated_at_ms = now_ms;
                    item.request_ids.push(req.request_id.clone());
                    save(state, item)?;
                    return Ok((item.clone(), None));
                }
            }
            let mut replaced = None;
            if req.replace_key.is_some() {
                for old in items.iter_mut().filter(|item| {
                    item.status == InboxStatus::Open
                        && item.session_id == req.session_id
                        && item.replace_key == req.replace_key
                }) {
                    old.status = InboxStatus::Replaced {
                        by_item_id: item_id.clone(),
                    };
                    old.updated_at_ms = now_ms;
                    save(state, old)?;
                    replaced = Some(old.item_id.clone());
                }
            }
            let item = InboxItem {
                item_id,
                session_id: req.session_id,
                request_ids: vec![req.request_id],
                kind: req.kind,
                question: req.question,
                options: req.options,
                blocking: req.blocking,
                replace_key: req.replace_key,
                content_digest,
                created_at_ms: now_ms,
                updated_at_ms: now_ms,
                status: InboxStatus::Open,
                mail_key: None,
                delivery_channel: None,
                answer_record: None,
                caller_detached: false,
                repeat_count: 1,
                last_repeated_at_ms: None,
            };
            save(state, &item)?;
            Ok((item, replaced))
        })?;
        if let Some(id) = replaced {
            self.notify(&id);
        }
        self.notify(&item.item_id);
        Ok(item)
    }

    fn mutate<T>(
        &self,
        item_id: &str,
        now_ms: u64,
        edit: impl FnOnce(&mut InboxItem) -> Result<T, InboxError>,
    ) -> Result<T, InboxError> {
        let result = self.store.update(now_ms, |state| {
            let Some(row) = state.inbox_items.get(item_id) else {
                return Ok(Err(InboxError::NotFound));
            };
            let mut item = decode(row)?;
            match edit(&mut item) {
                Ok(value) => {
                    save(state, &item)?;
                    Ok(Ok(value))
                }
                Err(error) => Ok(Err(error)),
            }
        })?;
        if result.is_ok() {
            self.notify(item_id);
        }
        result
    }

    pub fn answer_ask(
        &self,
        item_id: &str,
        request_id: &str,
        payload: AnswerPayload,
        now_ms: u64,
    ) -> Result<Claim<InboxAnswerRecord>, InboxError> {
        if request_id.is_empty() {
            return Err(InboxError::InvalidRequest);
        }
        self.mutate(item_id, now_ms, |item| {
            let answer_digest = match &item.kind {
                InboxKind::Question => {
                    if payload.sealed_payload.is_some() {
                        return Err(InboxError::InvalidRequest);
                    }
                    digest(
                        payload
                            .answer
                            .as_ref()
                            .ok_or(InboxError::InvalidRequest)?
                            .as_bytes(),
                    )
                }
                InboxKind::SecretRequest {
                    secret_name,
                    machine_attach_pubkey_b64,
                    ..
                } => {
                    if payload.answer.is_some() {
                        return Err(InboxError::InvalidRequest);
                    }
                    let sealed = payload
                        .sealed_payload
                        .as_ref()
                        .ok_or(InboxError::InvalidRequest)?;
                    if sealed.version != 1
                        || !valid_b64_len(&sealed.sender_ephemeral_pubkey_b64, 32)
                        || !valid_b64_len(&sealed.nonce_b64, 24)
                        || STANDARD
                            .decode(&sealed.ciphertext_b64)
                            .map_or(true, |bytes| bytes.len() < 16)
                    {
                        return Err(InboxError::InvalidRequest);
                    }
                    let key: [u8; 32] = STANDARD
                        .decode(machine_attach_pubkey_b64)
                        .map_err(|_| InboxError::InvalidRequest)?
                        .try_into()
                        .map_err(|_| InboxError::InvalidRequest)?;
                    if sealed.aad_sha256
                        != digest(&canonical_secret_aad(&key, item_id, secret_name))
                    {
                        return Err(InboxError::AadMismatch);
                    }
                    digest(&serde_json::to_vec(sealed).map_err(|_| InboxError::InvalidRequest)?)
                }
            };
            if let Some(record) = &item.answer_record {
                return Ok(
                    if same_attempt(
                        &record.request_id,
                        &record.answer_digest,
                        request_id,
                        &answer_digest,
                    ) {
                        Claim::Replayed(record.clone())
                    } else {
                        Claim::AlreadyAnswered
                    },
                );
            }
            if item.status != InboxStatus::Open {
                return Ok(Claim::AlreadyAnswered);
            }
            match item.kind {
                InboxKind::Question => {
                    item.mail_key = Some(format!("inbox-answer:{item_id}"));
                    if item.delivery_channel.is_none() && (!item.blocking || item.caller_detached) {
                        item.delivery_channel = Some(DeliveryChannel::IdleMailbox);
                    }
                }
                InboxKind::SecretRequest { .. } => {
                    item.delivery_channel = Some(DeliveryChannel::SecretCliOnly);
                    item.mail_key = None;
                }
            }
            let record = InboxAnswerRecord {
                request_id: request_id.into(),
                answer_digest,
                answer: payload.answer,
                sealed_payload: payload.sealed_payload,
                answered_at_ms: now_ms,
            };
            item.answer_record = Some(record.clone());
            item.status = InboxStatus::Answered;
            item.updated_at_ms = now_ms;
            Ok(Claim::Won(record))
        })
    }

    pub fn claim_delivery_channel(
        &self,
        item_id: &str,
        desired: DeliveryChannel,
    ) -> Result<DeliveryChannel, InboxError> {
        // Channel acquisition does not change the item's retention timestamp.
        self.mutate(item_id, 0, |item| {
            match item.kind {
                InboxKind::SecretRequest { .. } => {
                    if desired == DeliveryChannel::IdleMailbox {
                        return Err(InboxError::SecretMailForbidden);
                    }
                    if desired != DeliveryChannel::SecretCliOnly {
                        return Err(InboxError::InvalidRequest);
                    }
                }
                InboxKind::Question => {
                    if desired == DeliveryChannel::SecretCliOnly {
                        return Err(InboxError::InvalidRequest);
                    }
                }
            }
            if item.status != InboxStatus::Answered {
                return Err(InboxError::InvalidRequest);
            }
            if desired == DeliveryChannel::BlockingCliStdout && item.caller_detached {
                return Err(InboxError::DeliveryChannelClaimed);
            }
            if let Some(channel) = item.delivery_channel {
                if channel != desired {
                    return Err(InboxError::DeliveryChannelClaimed);
                }
            }
            item.delivery_channel = Some(desired);
            Ok(desired)
        })
    }

    pub fn mark_caller_detached(&self, item_id: &str, now_ms: u64) -> Result<(), InboxError> {
        self.mutate(item_id, now_ms, |item| {
            if matches!(
                item.status,
                InboxStatus::Cancelled
                    | InboxStatus::Replaced { .. }
                    | InboxStatus::ExpiredCallerGone
            ) {
                return Ok(());
            }
            item.caller_detached = true;
            match item.kind {
                InboxKind::SecretRequest { .. } => {
                    item.status = InboxStatus::ExpiredCallerGone;
                    item.answer_record = None;
                    item.mail_key = None;
                }
                InboxKind::Question => {
                    if item.status == InboxStatus::Answered && item.delivery_channel.is_none() {
                        item.delivery_channel = Some(DeliveryChannel::IdleMailbox);
                    }
                }
            }
            item.updated_at_ms = now_ms;
            Ok(())
        })
    }

    pub fn cancel_ask(
        &self,
        item_id: &str,
        request_id: &str,
        now_ms: u64,
    ) -> Result<(), InboxError> {
        if request_id.is_empty() {
            return Err(InboxError::InvalidRequest);
        }
        self.mutate(item_id, now_ms, |item| {
            match item.status {
                InboxStatus::Answered => return Err(InboxError::AlreadyAnswered),
                InboxStatus::Open => {
                    item.status = InboxStatus::Cancelled;
                    item.updated_at_ms = now_ms;
                }
                InboxStatus::Cancelled
                | InboxStatus::Replaced { .. }
                | InboxStatus::ExpiredCallerGone => {}
            }
            Ok(())
        })
    }

    pub async fn await_answer(
        &self,
        item_id: &str,
        mut cancel: oneshot::Receiver<()>,
        timeout: Duration,
    ) -> Result<InboxAnswerRecord, InboxError> {
        let mut changes = self.subscribe(item_id);
        let wait = async {
            loop {
                let inbox = self.clone();
                let id = item_id.to_owned();
                let item = ferryx_foundation::blocking::run_blocking(move || Ok(inbox.get(&id)))
                    .await
                    .map_err(|_| InboxError::WorkerFailed)??;
                match item.status {
                    InboxStatus::Answered => {
                        return item.answer_record.ok_or(InboxError::InvalidRequest)
                    }
                    InboxStatus::Cancelled => return Err(InboxError::Cancelled),
                    InboxStatus::Replaced { by_item_id } => {
                        return Err(InboxError::Replaced { by_item_id })
                    }
                    InboxStatus::ExpiredCallerGone => return Err(InboxError::ExpiredCallerGone),
                    InboxStatus::Open => {}
                }
                tokio::select! {
                    _ = &mut cancel => return Err(InboxError::Cancelled),
                    changed = changes.changed() => changed.map_err(|_| InboxError::Cancelled)?,
                }
            }
        };
        tokio::time::timeout(timeout, wait)
            .await
            .map_err(|_| InboxError::Timeout)?
    }
}

fn valid_b64_len(value: &str, len: usize) -> bool {
    STANDARD.decode(value).is_ok_and(|bytes| bytes.len() == len)
}
