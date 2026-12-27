//! Epoch-checked delivery of durable IMAP mutation intents.
//!
//! Every database step runs in its own short lease of the shared connection;
//! credential refresh, the IMAP connect and the mutation itself run with no
//! lease held (B6).
//!
//! An intent queued by a mail rule may already have been carried out by the
//! same rule on another device, so its server item is re-read first; an item
//! that moved or is gone completes the intent without touching the server.
//!
//! A queued intent ends one of four ways (B5):
//! - delivered: acknowledged and removed;
//! - unreachable (no connection, credentials refused): left untouched and not
//!   counted, so being offline never discards intent;
//! - failed after the server was reached: the attempt is counted and the row
//!   is dead-lettered after [`offline_queue::MAX_MUTATION_ATTEMPTS`], or at
//!   once when the failure can never clear (no UIDPLUS/MOVE, no addressable
//!   UID, no recorded UIDVALIDITY, unknown mailbox);
//! - the mailbox epoch changed: the UIDs it names now mean other messages, so
//!   the row is dropped.
//!
//! A dead-lettered or dropped intent stops hiding its UID from sync, and is
//! reported through the backend event callback as
//! `emit_event("mutationFailed", account_id, <op>, {"emailIds":[..],"error":".."})`
//! (contract C1).
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use crate::account::{connect_mailbox_with_retry_pooled, resolve_account_auth_pooled, safe_logout};
use crate::error::{MailFfiError, Result};
use crate::ffi::organize_api::{complete_rule_execution, RuleOrigin};
use ferryx_mail_core::db::SqlitePool;
use ferryx_mail_core::error::AppError;
use ferryx_mail_core::mailbox::{store, MailboxBackend, MessageFlag, MessageRef};
use ferryx_mail_core::services::offline_queue::{self, MutationFailure, PendingMutation};
use rusqlite::OptionalExtension as _;

/// How many intents one flush delivers per account.
const FLUSH_BATCH: usize = 50;
/// UID STORE chunk size for batched flag delivery.
const BULK_UID_CHUNK: usize = 500;

/// The result of one delivery attempt.
#[derive(Debug)]
pub(super) enum Outcome {
    /// The server applied the intent and the row was removed.
    Delivered,
    /// The server could not be reached; nothing was counted.
    Unreachable(MailFfiError),
    /// The server was reached but refused; the row stays for another attempt.
    Retained(MailFfiError),
    /// The row was dead-lettered or dropped and reported to the user.
    Discarded(String),
}

enum Failure {
    Unreachable(MailFfiError),
    Counted(MailFfiError),
    Permanent(String),
    EpochChanged(String),
}

fn lease(pool: &SqlitePool) -> Result<ferryx_mail_core::db::DbConnection<'_>> {
    pool.get().map_err(|e| MailFfiError::Pool(e.to_string()))
}

/// Delivers one intent and acknowledges it, settling a failure in the queue.
/// `Err` is reserved for the store itself failing.
pub(super) fn deliver(
    pool: &SqlitePool,
    key: &[u8; 32],
    mutation: &PendingMutation,
) -> Result<Outcome> {
    let mut outcomes = deliver_batch(pool, key, std::slice::from_ref(mutation))?;
    outcomes
        .pop()
        .ok_or_else(|| MailFfiError::Internal("batch delivery produced no outcome".into()))
}

#[derive(Clone, PartialEq, Eq)]
enum BulkOp {
    SetFlag(MessageFlag),
    RemoveFlag(MessageFlag),
    Move(String),
    Delete,
}

fn bulk_op_for(mutation: &PendingMutation) -> Option<BulkOp> {
    match mutation.mutation_type.as_str() {
        "mark_read" => Some(BulkOp::SetFlag(MessageFlag::Seen)),
        "mark_unread" => Some(BulkOp::RemoveFlag(MessageFlag::Seen)),
        "star" => Some(BulkOp::SetFlag(MessageFlag::Flagged)),
        "unstar" => Some(BulkOp::RemoveFlag(MessageFlag::Flagged)),
        "move" => mutation.target_folder.clone().map(BulkOp::Move),
        "delete" | "permanent_delete" => Some(BulkOp::Delete),
        _ => None,
    }
}

fn effective_uid(
    item: &PreparedMutation<'_>,
    folder: &str,
    adopted_uids: &HashMap<(String, String), u32>,
) -> Option<u32> {
    item.stored_uid.or_else(|| {
        item.message_id.as_deref().and_then(|mid| {
            adopted_uids
                .get(&(folder.to_string(), mid.to_string()))
                .copied()
        })
    })
}

fn execute_single_item(
    mailbox: &mut dyn MailboxBackend,
    folder: &str,
    item: &PreparedMutation<'_>,
    message: MessageRef,
    exec_results: &mut Vec<(usize, std::result::Result<Option<AdoptedUid>, Failure>)>,
    pending_move_adoptions: &mut BTreeMap<String, Vec<Adoption>>,
) -> std::result::Result<(), MailFfiError> {
    let one = std::slice::from_ref(&message);
    let result = match item.mutation.mutation_type.as_str() {
        "mark_read" => mailbox.set_flag(folder, one, MessageFlag::Seen, true),
        "mark_unread" => mailbox.set_flag(folder, one, MessageFlag::Seen, false),
        "star" => mailbox.set_flag(folder, one, MessageFlag::Flagged, true),
        "unstar" => mailbox.set_flag(folder, one, MessageFlag::Flagged, false),
        "delete" | "permanent_delete" => mailbox.delete_messages(folder, one),
        "move" => match item.mutation.target_folder.as_deref() {
            Some(target) => match mailbox.move_messages(folder, one, target) {
                Ok(()) => {
                    let slot = exec_results.len();
                    if let Some(message_id) = item.message_id.clone() {
                        pending_move_adoptions
                            .entry(target.to_string())
                            .or_default()
                            .push(Adoption {
                                slot,
                                message_id,
                                remote_id: item.remote_id.clone(),
                            });
                    }
                    exec_results.push((item.index, Ok(None)));
                    return Ok(());
                }
                Err(err) => Err(err),
            },
            None => {
                exec_results.push((
                    item.index,
                    Err(Failure::Permanent("move has no target mailbox".into())),
                ));
                return Ok(());
            }
        },
        _ => {
            exec_results.push((
                item.index,
                Err(Failure::Permanent("unsupported mail mutation".into())),
            ));
            return Ok(());
        }
    };

    match result {
        Ok(()) => {
            exec_results.push((item.index, Ok(None)));
            Ok(())
        }
        Err(err) => {
            if is_unreachable(mailbox, &err) {
                Err(err.into())
            } else {
                exec_results.push((item.index, Err(classify(err))));
                Ok(())
            }
        }
    }
}

fn flush_target_adoptions(
    mailbox: &mut dyn MailboxBackend,
    target: &str,
    lookups: Vec<Adoption>,
    exec_results: &mut [(usize, std::result::Result<Option<AdoptedUid>, Failure>)],
    adopted_uids: &mut HashMap<(String, String), u32>,
) -> std::result::Result<(), MailFfiError> {
    for Adoption {
        slot,
        message_id,
        remote_id,
    } in lookups
    {
        match mailbox.find_moved(target, &message_id, remote_id.as_deref()) {
            Ok(Some(moved)) => {
                // Without a number yet, follow-ups look the message up again.
                if moved.uid != 0 {
                    adopted_uids.insert((target.to_string(), message_id.clone()), moved.uid);
                }
                if let Ok(adopted) = &mut exec_results[slot].1 {
                    *adopted = Some((target.to_string(), message_id, moved));
                }
            }
            Ok(None) => {}
            Err(err) => {
                if is_unreachable(mailbox, &err) {
                    return Err(err.into());
                }
                // The move already happened; failing to learn the new UID
                // only delays adoption until the next sync.
            }
        }
    }
    Ok(())
}

fn settle_failure(
    pool: &SqlitePool,
    mutation: &PendingMutation,
    failure: Failure,
) -> Result<Outcome> {
    match failure {
        Failure::Unreachable(error) => Ok(Outcome::Unreachable(error)),
        Failure::Counted(error) => {
            let message = error.to_string();
            let settled = {
                let conn = lease(pool)?;
                offline_queue::record_mutation_failure(&conn, &mutation.id, &message, false)?
            };
            match settled {
                MutationFailure::Retained(_) => Ok(Outcome::Retained(error)),
                MutationFailure::DeadLettered => {
                    discard(pool, mutation, &message, false)?;
                    Ok(Outcome::Discarded(message))
                }
            }
        }
        Failure::Permanent(message) => {
            {
                let conn = lease(pool)?;
                offline_queue::record_mutation_failure(&conn, &mutation.id, &message, true)?;
            }
            discard(pool, mutation, &message, false)?;
            Ok(Outcome::Discarded(message))
        }
        Failure::EpochChanged(message) => {
            discard(pool, mutation, &message, true)?;
            Ok(Outcome::Discarded(message))
        }
    }
}

fn payload(mutation: &PendingMutation) -> serde_json::Value {
    mutation
        .payload_json
        .as_deref()
        .and_then(|raw| serde_json::from_str(raw).ok())
        .unwrap_or_else(|| serde_json::json!({}))
}

struct PreparedMutation<'a> {
    index: usize,
    mutation: &'a PendingMutation,
    folder: String,
    epoch: u32,
    stored_uid: Option<u32>,
    remote_id: Option<String>,
    message_id: Option<String>,
    from_rule: bool,
}

impl PreparedMutation<'_> {
    fn message(&self, uid: u32) -> MessageRef {
        MessageRef {
            uid,
            remote_id: self.remote_id.clone(),
        }
    }
}

/// Whether the re-read showed that a rule's item left its mailbox.
fn is_gone(item: &PreparedMutation<'_>, server_uids: &Option<HashSet<u32>>) -> bool {
    item.from_rule
        && item
            .stored_uid
            .zip(server_uids.as_ref())
            .is_some_and(|(uid, present)| !present.contains(&uid))
}

type AdoptedUid = (String, String, MessageRef);

/// A delivered move whose UID in the target is still to be looked up.
struct Adoption {
    slot: usize,
    message_id: String,
    /// The id the message had in its source folder.
    remote_id: Option<String>,
}

/// Whether nothing more can be delivered now. A backend that makes one request per operation
/// has no session that could break: a network error, throttling included, says the same. A
/// server that failed one request may still accept the next, so that is counted.
fn is_unreachable(mailbox: &dyn MailboxBackend, error: &AppError) -> bool {
    mailbox.is_connection_broken()
        || (!mailbox.lists_by_uid() && matches!(error, AppError::Network(_)))
}

/// Delivers a batch of intents grouped by account and contiguous FIFO folder
/// runs: opens ONE IMAP session per account, validates UIDVALIDITY once per
/// `(folder, epoch)`, coalesces contiguous bulk-capable mutations (`mark_read`,
/// `mark_unread`, `star`, `unstar`, `move`, `delete`/`permanent_delete`) into
/// chunked UID commands with item-by-item fallback on server refusals, flushes
/// post-move UID adoption before any later run targeting the destination folder,
/// aborts immediately on transport drops without counting unattempted items,
/// logs out once, and settles acknowledgements in one SQLite transaction per
/// account. Returns one [`Outcome`] per input mutation in input order.
pub(super) fn deliver_batch(
    pool: &SqlitePool,
    key: &[u8; 32],
    mutations: &[PendingMutation],
) -> Result<Vec<Outcome>> {
    if mutations.is_empty() {
        return Ok(Vec::new());
    }

    let mut outcomes: Vec<Option<Outcome>> = (0..mutations.len()).map(|_| None).collect();
    let mut by_account: BTreeMap<&str, Vec<usize>> = BTreeMap::new();
    for (idx, mutation) in mutations.iter().enumerate() {
        by_account
            .entry(mutation.account_id.as_str())
            .or_default()
            .push(idx);
    }

    for (account_id, account_indices) in by_account {
        // 1. Fast-fail local validation before acquiring any IMAP session.
        let mut candidates: Vec<PreparedMutation<'_>> = Vec::with_capacity(account_indices.len());
        for &idx in &account_indices {
            let mutation = &mutations[idx];
            let payload = payload(mutation);
            let message_id = payload
                .get("message_id")
                .and_then(|v| v.as_str())
                .map(str::to_string);
            let remote_id = payload
                .get("remote_id")
                .and_then(|v| v.as_str())
                .map(str::to_string);
            let Some(epoch) = payload
                .get("uid_validity")
                .and_then(|v| v.as_u64())
                .and_then(|v| u32::try_from(v).ok())
                .filter(|v| *v != 0)
            else {
                outcomes[idx] = Some(settle_failure(
                    pool,
                    mutation,
                    Failure::Permanent("mail mutation has no valid UIDVALIDITY".into()),
                )?);
                continue;
            };
            let stored_uid = mutation
                .email_uid
                .and_then(|v| u32::try_from(v).ok())
                .filter(|v| *v != 0);
            let Some(folder) = mutation.folder_path.clone() else {
                outcomes[idx] = Some(settle_failure(
                    pool,
                    mutation,
                    Failure::Permanent("mail mutation has no mailbox".into()),
                )?);
                continue;
            };
            if stored_uid.is_none() && message_id.is_none() {
                outcomes[idx] = Some(settle_failure(
                    pool,
                    mutation,
                    Failure::Permanent("mail mutation has no valid UID".into()),
                )?);
                continue;
            }
            candidates.push(PreparedMutation {
                index: idx,
                mutation,
                folder,
                epoch,
                stored_uid,
                remote_id,
                message_id,
                from_rule: RuleOrigin::from_payload(&payload).is_some(),
            });
        }
        if candidates.is_empty() {
            continue;
        }

        // 2. Check local mailbox epochs in one short SQLite lease.
        let unique_folders: BTreeSet<&str> = candidates.iter().map(|c| c.folder.as_str()).collect();
        let local_epochs_result: std::result::Result<HashMap<String, Option<i64>>, MailFfiError> =
            (|| {
                let conn = lease(pool)?;
                let mut map = HashMap::with_capacity(unique_folders.len());
                for folder in unique_folders {
                    let epoch: Option<i64> = conn
                        .query_row(
                            "SELECT uid_validity FROM folders WHERE account_id = ?1 AND path = ?2",
                            rusqlite::params![account_id, folder],
                            |row| row.get(0),
                        )
                        .map(Some)
                        .or_else(|err| match err {
                            rusqlite::Error::QueryReturnedNoRows => Ok(None),
                            other => Err(other),
                        })?;
                    map.insert(folder.to_string(), epoch);
                }
                Ok(map)
            })();
        let local_epochs = match local_epochs_result {
            Ok(map) => map,
            Err(error) => {
                let message = error.to_string();
                let mut first = Some(error);
                for c in candidates {
                    let err = first
                        .take()
                        .unwrap_or_else(|| MailFfiError::Internal(message.clone()));
                    outcomes[c.index] = Some(Outcome::Unreachable(err));
                }
                continue;
            }
        };

        // Group into contiguous same-folder runs preserving input FIFO causal order
        // (e.g. a move INBOX -> Archive stays ahead of follow-up mutations in Archive).
        let mut folder_runs: Vec<(String, Vec<PreparedMutation<'_>>)> = Vec::new();
        for c in candidates {
            match local_epochs.get(&c.folder).copied().flatten() {
                None => {
                    outcomes[c.index] = Some(settle_failure(
                        pool,
                        c.mutation,
                        Failure::Permanent(format!("mailbox {} no longer exists", c.folder)),
                    )?);
                }
                // Sync already saw the mailbox reset: the queued UID names another message.
                Some(local) if local != 0 && local != i64::from(c.epoch) => {
                    outcomes[c.index] = Some(settle_failure(
                        pool,
                        c.mutation,
                        Failure::EpochChanged(format!(
                            "mailbox {} was reset (UIDVALIDITY changed)",
                            c.folder
                        )),
                    )?);
                }
                Some(_) => {
                    if let Some((last_folder, last_items)) = folder_runs.last_mut() {
                        if last_folder == &c.folder {
                            last_items.push(c);
                            continue;
                        }
                    }
                    let folder = c.folder.clone();
                    folder_runs.push((folder, vec![c]));
                }
            }
        }
        if folder_runs.is_empty() {
            continue;
        }

        // 3. Resolve credentials and open ONE IMAP connection for this account.
        let mut resolved = match resolve_account_auth_pooled(pool, key, account_id) {
            Ok(resolved) => resolved,
            Err(error) => {
                let message = error.to_string();
                let mut first = Some(error);
                for (_, items) in folder_runs {
                    for item in items {
                        let err = first
                            .take()
                            .unwrap_or_else(|| MailFfiError::Internal(message.clone()));
                        outcomes[item.index] = Some(Outcome::Unreachable(err));
                    }
                }
                continue;
            }
        };
        let mut client = match connect_mailbox_with_retry_pooled(pool, key, &mut resolved) {
            Ok(client) => client,
            Err(error) => {
                let message = error.to_string();
                let mut first = Some(error);
                for (_, items) in folder_runs {
                    for item in items {
                        let err = first
                            .take()
                            .unwrap_or_else(|| MailFfiError::Internal(message.clone()));
                        outcomes[item.index] = Some(Outcome::Unreachable(err));
                    }
                }
                continue;
            }
        };

        // 4. Execute each contiguous folder run in FIFO order over the single authenticated session.
        enum EpochCheck {
            Ok,
            EpochChanged(String),
            Counted(String),
        }
        let mut epoch_checks: HashMap<(String, u32), EpochCheck> = HashMap::new();
        let mut pending_move_adoptions: BTreeMap<String, Vec<Adoption>> = BTreeMap::new();
        let mut adopted_uids: HashMap<(String, String), u32> = HashMap::new();
        let mut exec_results: Vec<(usize, std::result::Result<Option<AdoptedUid>, Failure>)> =
            Vec::new();
        let mut transport_drop: Option<MailFfiError> = None;
        let mut gone: HashSet<usize> = HashSet::new();

        'account_runs: for (folder, items) in folder_runs {
            let mut pos = 0;
            let mut server_uids: Option<HashSet<u32>> = None;

            while pos < items.len() {
                let item = &items[pos];
                let epoch_key = (folder.clone(), item.epoch);
                match epoch_checks.get(&epoch_key) {
                    Some(EpochCheck::Ok) => {}
                    Some(EpochCheck::EpochChanged(msg)) => {
                        exec_results.push((item.index, Err(Failure::EpochChanged(msg.clone()))));
                        pos += 1;
                        continue;
                    }
                    Some(EpochCheck::Counted(msg)) => {
                        exec_results.push((
                            item.index,
                            Err(Failure::Counted(MailFfiError::Internal(msg.clone()))),
                        ));
                        pos += 1;
                        continue;
                    }
                    None => match client.validate_epoch(&folder, item.epoch) {
                        Ok(()) => {
                            epoch_checks.insert(epoch_key, EpochCheck::Ok);
                        }
                        Err(AppError::Validation(msg)) => {
                            epoch_checks.insert(epoch_key, EpochCheck::EpochChanged(msg.clone()));
                            exec_results.push((item.index, Err(Failure::EpochChanged(msg))));
                            pos += 1;
                            continue;
                        }
                        Err(other) => {
                            if is_unreachable(client.as_ref(), &other) {
                                transport_drop = Some(other.into());
                                break 'account_runs;
                            }
                            let msg = other.to_string();
                            epoch_checks.insert(epoch_key, EpochCheck::Counted(msg));
                            exec_results.push((item.index, Err(Failure::Counted(other.into()))));
                            pos += 1;
                            continue;
                        }
                    },
                }

                // Flush any pending post-move adoptions targeting this folder before executing
                // follow-up mutations here so placeholder UIDs resolve immediately.
                if let Some(lookups) = pending_move_adoptions.remove(&folder) {
                    if let Err(drop_err) = flush_target_adoptions(
                        client.as_mut(),
                        &folder,
                        lookups,
                        &mut exec_results,
                        &mut adopted_uids,
                    ) {
                        transport_drop = Some(drop_err);
                        break 'account_runs;
                    }
                }

                // Re-read the server items of rule intents once per mailbox run. Without
                // server flags the mail is local (POP3) and cannot have gone elsewhere.
                if server_uids.is_none()
                    && client.capabilities().flags
                    && items[pos..].iter().any(|it| it.from_rule)
                {
                    let messages: Vec<MessageRef> = items[pos..]
                        .iter()
                        .filter(|it| it.from_rule)
                        .filter_map(|it| it.stored_uid.map(|uid| it.message(uid)))
                        .collect();
                    match client.message_flags(&folder, &messages) {
                        Ok((found, _)) => {
                            server_uids = Some(found.into_iter().map(|(uid, ..)| uid).collect());
                        }
                        Err(err) => {
                            if is_unreachable(client.as_ref(), &err) {
                                transport_drop = Some(err.into());
                                break 'account_runs;
                            }
                            exec_results.push((item.index, Err(classify(err))));
                            pos += 1;
                            continue;
                        }
                    }
                }
                if is_gone(item, &server_uids) {
                    // Already moved or deleted: the intent is complete. A move
                    // still adopts the UID the message has in its target.
                    if item.mutation.mutation_type == "move" {
                        if let (Some(target), Some(message_id)) =
                            (item.mutation.target_folder.clone(), item.message_id.clone())
                        {
                            pending_move_adoptions
                                .entry(target)
                                .or_default()
                                .push(Adoption {
                                    slot: exec_results.len(),
                                    message_id,
                                    remote_id: item.remote_id.clone(),
                                });
                        }
                    }
                    gone.insert(item.index);
                    exec_results.push((item.index, Ok(None)));
                    pos += 1;
                    continue;
                }

                // Coalesce contiguous runs of bulk-capable mutations with resolved UIDs.
                let first_uid = effective_uid(item, &folder, &adopted_uids);
                if let (Some(_), Some(op)) = (first_uid, bulk_op_for(item.mutation)) {
                    let mut end = pos + 1;
                    while end < items.len()
                        && end - pos < BULK_UID_CHUNK
                        && items[end].epoch == item.epoch
                        && effective_uid(&items[end], &folder, &adopted_uids).is_some()
                        && bulk_op_for(items[end].mutation).as_ref() == Some(&op)
                        && !is_gone(&items[end], &server_uids)
                    {
                        end += 1;
                    }
                    if end - pos > 1 {
                        let mut messages: Vec<MessageRef> = Vec::with_capacity(end - pos);
                        for it in &items[pos..end] {
                            if let Some(uid) = effective_uid(it, &folder, &adopted_uids) {
                                if !messages.iter().any(|message| message.uid == uid) {
                                    messages.push(it.message(uid));
                                }
                            }
                        }
                        let bulk_res = match &op {
                            BulkOp::SetFlag(flag) => {
                                client.set_flag(&folder, &messages, *flag, true)
                            }
                            BulkOp::RemoveFlag(flag) => {
                                client.set_flag(&folder, &messages, *flag, false)
                            }
                            BulkOp::Move(target) => {
                                client.move_messages(&folder, &messages, target)
                            }
                            BulkOp::Delete => client.delete_messages(&folder, &messages),
                        };
                        match bulk_res {
                            Ok(()) => {
                                for it in &items[pos..end] {
                                    if let BulkOp::Move(ref target) = op {
                                        if let Some(message_id) = it.message_id.clone() {
                                            let slot = exec_results.len();
                                            pending_move_adoptions
                                                .entry(target.clone())
                                                .or_default()
                                                .push(Adoption {
                                                    slot,
                                                    message_id,
                                                    remote_id: it.remote_id.clone(),
                                                });
                                        }
                                    }
                                    exec_results.push((it.index, Ok(None)));
                                }
                            }
                            Err(AppError::Validation(msg)) => {
                                for it in &items[pos..end] {
                                    exec_results
                                        .push((it.index, Err(Failure::Permanent(msg.clone()))));
                                }
                            }
                            Err(other) => {
                                if is_unreachable(client.as_ref(), &other) {
                                    transport_drop = Some(other.into());
                                    break 'account_runs;
                                }
                                // Server refused the multi-UID command (NO/BAD) while keeping
                                // the connection alive: fall back item-by-item so one bad UID
                                // does not fail healthy sibling UIDs.
                                for it in &items[pos..end] {
                                    let uid = effective_uid(it, &folder, &adopted_uids)
                                        .expect("coalesced bulk item must have resolved UID");
                                    if let Err(drop_err) = execute_single_item(
                                        client.as_mut(),
                                        &folder,
                                        it,
                                        it.message(uid),
                                        &mut exec_results,
                                        &mut pending_move_adoptions,
                                    ) {
                                        transport_drop = Some(drop_err);
                                        break 'account_runs;
                                    }
                                }
                            }
                        }
                        pos = end;
                        continue;
                    }
                }

                let message = match first_uid {
                    Some(uid) => item.message(uid),
                    None => {
                        let message_id = item.message_id.as_deref().unwrap_or_default();
                        match client.find_by_message_id(&folder, message_id) {
                            Ok(Some(found)) => found,
                            Ok(None) => {
                                exec_results.push((
                                    item.index,
                                    Err(Failure::Counted(MailFfiError::Internal(
                                        "mail mutation UID is not resolvable yet".into(),
                                    ))),
                                ));
                                pos += 1;
                                continue;
                            }
                            Err(err) => {
                                if is_unreachable(client.as_ref(), &err) {
                                    transport_drop = Some(err.into());
                                    break 'account_runs;
                                }
                                exec_results.push((item.index, Err(classify(err))));
                                pos += 1;
                                continue;
                            }
                        }
                    }
                };

                if let Err(drop_err) = execute_single_item(
                    client.as_mut(),
                    &folder,
                    item,
                    message,
                    &mut exec_results,
                    &mut pending_move_adoptions,
                ) {
                    transport_drop = Some(drop_err);
                    break 'account_runs;
                }
                pos += 1;
            }
        }

        // Adopt any remaining moved UIDs grouped by target mailbox so each target is
        // selected once instead of ping-ponging SELECT source <-> SELECT target.
        if transport_drop.is_none() && !client.is_connection_broken() {
            for (target, lookups) in pending_move_adoptions {
                if flush_target_adoptions(
                    client.as_mut(),
                    &target,
                    lookups,
                    &mut exec_results,
                    &mut adopted_uids,
                )
                .is_err()
                {
                    break;
                }
            }
        }
        safe_logout(client);

        // 5. Settle acknowledgements in one SQLite transaction for all delivered items.
        let mut delivered_items: Vec<(usize, Option<AdoptedUid>)> = Vec::new();
        let mut failed_items: Vec<(usize, Failure)> = Vec::new();
        for (idx, result) in exec_results {
            match result {
                Ok(adopted) => delivered_items.push((idx, adopted)),
                Err(failure) => failed_items.push((idx, failure)),
            }
        }

        if !delivered_items.is_empty() {
            let conn = lease(pool)?;
            let tx = conn.unchecked_transaction()?;
            for (idx, adopted) in &delivered_items {
                let mutation = &mutations[*idx];
                let payload = payload(mutation);
                if let Some((target, message_id, moved)) = adopted {
                    adopt_resolved_uid(&tx, account_id, target, message_id, moved)?;
                } else if gone.contains(idx) && mutation.mutation_type == "move" {
                    // Not found in the target either: let the next sync show it
                    // wherever the server holds it.
                    if let (Some(target), Some(message_id)) = (
                        mutation.target_folder.as_deref(),
                        payload.get("message_id").and_then(|v| v.as_str()),
                    ) {
                        remove_move_placeholder(&tx, account_id, target, message_id)?;
                    }
                }
                offline_queue::remove_mutation(&tx, &mutation.id)?;
                if let Some(origin) = RuleOrigin::from_payload(&payload) {
                    complete_rule_execution(&tx, account_id, &origin)?;
                }
            }
            tx.commit()?;
            for (idx, _) in delivered_items {
                outcomes[idx] = Some(Outcome::Delivered);
            }
        }

        for (idx, failure) in failed_items {
            outcomes[idx] = Some(settle_failure(pool, &mutations[idx], failure)?);
        }

        // Any item that triggered or followed a mid-batch transport drop remains
        // queued and uncounted so connectivity loss never increments attempts.
        if let Some(error) = transport_drop {
            let message = error.to_string();
            let mut first = Some(error);
            for &idx in &account_indices {
                if outcomes[idx].is_none() {
                    let err = first
                        .take()
                        .unwrap_or_else(|| MailFfiError::Internal(message.clone()));
                    outcomes[idx] = Some(Outcome::Unreachable(err));
                }
            }
        }
    }

    outcomes
        .into_iter()
        .map(|slot| {
            slot.ok_or_else(|| MailFfiError::Internal("missing batch delivery outcome".into()))
        })
        .collect()
}

/// A refusal that names a missing server capability can never clear; anything
/// else is counted toward the dead-letter limit.
fn classify(error: AppError) -> Failure {
    match error {
        AppError::Validation(message) => Failure::Permanent(message),
        other => Failure::Counted(other.into()),
    }
}

/// Reports a dead-lettered (`drop == false`) or dropped intent and removes the
/// local traces that only made sense while it was pending.
fn discard(pool: &SqlitePool, mutation: &PendingMutation, error: &str, drop: bool) -> Result<()> {
    let message_id = payload(mutation)
        .get("message_id")
        .and_then(|v| v.as_str())
        .map(str::to_string);
    let email_ids = {
        let conn = lease(pool)?;
        let ids = affected_email_ids(&conn, mutation, message_id.as_deref())?;
        if drop {
            offline_queue::remove_mutation(&conn, &mutation.id)?;
        }
        // A listing of changes alone would not name the unchanged message again.
        if mutation.mutation_type != "move" {
            reread(&conn, mutation)?;
        } else if !restore_to_source(&conn, mutation)? {
            // The local row sits in the target under a placeholder UID that no
            // sync will ever adopt. Removing it lets the next sync show the
            // message wherever the server actually holds it.
            if let (Some(target), Some(message_id)) =
                (mutation.target_folder.as_deref(), message_id.as_deref())
            {
                remove_move_placeholder(&conn, &mutation.account_id, target, message_id)?;
            }
            if let Some(source) = mutation.folder_path.as_deref() {
                store::require_full_listing(&conn, &mutation.account_id, source)?;
            }
        }
        ids
    };
    log::warn!(
        "[mail-ffi] {} intent {} for {} discarded: {error}",
        mutation.mutation_type,
        mutation.id,
        mutation.account_id
    );
    emit_mutation_failed(
        &mutation.account_id,
        &mutation.mutation_type,
        &email_ids,
        error,
    );
    Ok(())
}

/// Has the next listing read the message of a refused flag change or delete again, which puts
/// back what the server holds. IMAP reconciles flags by itself.
fn reread(conn: &rusqlite::Connection, mutation: &PendingMutation) -> Result<()> {
    let (Some(folder), Some(uid)) = (mutation.folder_path.as_deref(), mutation.email_uid) else {
        return Ok(());
    };
    let fields = payload(mutation);
    let remote_id = fields.get("remote_id").and_then(|v| v.as_str());
    store::request_reread(conn, &mutation.account_id, folder, uid, remote_id)?;
    Ok(())
}

/// Puts the row of a refused move back under the UID it had in its source folder. `false` when
/// the store no longer knows that place: only backends with opaque ids keep it.
fn restore_to_source(conn: &rusqlite::Connection, mutation: &PendingMutation) -> Result<bool> {
    let fields = payload(mutation);
    let (Some(source), Some(target), Some(remote_id), Some(epoch)) = (
        mutation.folder_path.as_deref(),
        mutation.target_folder.as_deref(),
        fields.get("remote_id").and_then(|v| v.as_str()),
        fields.get("uid_validity").and_then(|v| v.as_i64()),
    ) else {
        return Ok(false);
    };
    let Some((folder_id, uid)) =
        store::known_place(conn, &mutation.account_id, source, epoch, remote_id)?
    else {
        return Ok(false);
    };
    let restored = conn.execute(
        "UPDATE OR IGNORE emails SET folder_id = ?1, uid = ?2
          WHERE account_id = ?3 AND remote_id = ?4 AND uid < 0
            AND folder_id = (SELECT id FROM folders WHERE account_id = ?3 AND path = ?5)",
        rusqlite::params![folder_id, uid, mutation.account_id, remote_id, target],
    )?;
    Ok(restored > 0)
}

fn affected_email_ids(
    conn: &rusqlite::Connection,
    mutation: &PendingMutation,
    message_id: Option<&str>,
) -> Result<Vec<String>> {
    let mut ids = Vec::new();
    if let (Some(uid), Some(folder)) = (
        mutation.email_uid.filter(|uid| *uid != 0),
        mutation.folder_path.as_deref(),
    ) {
        let mut statement = conn.prepare(
            "SELECT e.id FROM emails e JOIN folders f ON f.id = e.folder_id
              WHERE e.account_id = ?1 AND f.path = ?2 AND e.uid = ?3",
        )?;
        let rows = statement
            .query_map(rusqlite::params![mutation.account_id, folder, uid], |row| {
                row.get::<_, String>(0)
            })?;
        ids.extend(rows.filter_map(std::result::Result::ok));
    }
    if let Some(message_id) = message_id.filter(|value| !value.is_empty()) {
        let mut statement =
            conn.prepare("SELECT id FROM emails WHERE account_id = ?1 AND message_id = ?2")?;
        let rows = statement
            .query_map(rusqlite::params![mutation.account_id, message_id], |row| {
                row.get::<_, String>(0)
            })?;
        ids.extend(rows.filter_map(std::result::Result::ok));
    }
    ids.sort();
    ids.dedup();
    Ok(ids)
}

/// `mutationFailed` (contract C1), carried by the generic backend event
/// callback: the operation rides in the `provider` slot and the reason is JSON.
fn emit_mutation_failed(account_id: &str, op: &str, email_ids: &[String], error: &str) {
    let reason = serde_json::json!({ "emailIds": email_ids, "error": error }).to_string();
    crate::ffi::emit_event("mutationFailed", account_id, op, &reason);
}

/// Replace the negative placeholder UID a folder move parks on the moved row
/// once the server reports the real UID it now has in the target mailbox.
fn adopt_resolved_uid(
    conn: &rusqlite::Connection,
    account_id: &str,
    folder_path: &str,
    message_id: &str,
    moved: &MessageRef,
) -> Result<()> {
    // Copies of one message share its Message-ID: the row that carries the id comes first.
    let placeholder: Option<String> = conn
        .query_row(
            "SELECT e.id FROM emails e JOIN folders f ON f.id = e.folder_id
              WHERE e.account_id = ?1 AND f.path = ?2 AND e.uid < 0
                AND (e.message_id = ?3 OR e.remote_id = ?4)
              ORDER BY (e.remote_id IS ?4) DESC, e.uid DESC LIMIT 1",
            rusqlite::params![account_id, folder_path, message_id, moved.remote_id],
            |row| row.get(0),
        )
        .optional()?;
    let uid = match (moved.uid, moved.remote_id.as_deref()) {
        (0, Some(remote_id)) => {
            let folder_id: String = conn.query_row(
                "SELECT id FROM folders WHERE account_id = ?1 AND path = ?2",
                rusqlite::params![account_id, folder_path],
                |row| row.get(0),
            )?;
            let uid = store::assign_uid(conn, &folder_id, remote_id)?;
            conn.execute(
                "UPDATE emails SET remote_id = ?1 WHERE id = ?2",
                rusqlite::params![remote_id, placeholder],
            )?;
            uid
        }
        (uid, _) => uid,
    };
    conn.execute(
        "UPDATE OR IGNORE emails SET uid = ?1 WHERE id = ?2",
        rusqlite::params![i64::from(uid), placeholder],
    )?;
    // A placeholder left over means a sync already cached the real row.
    remove_move_placeholder(conn, account_id, folder_path, message_id)
}

/// Drops the local row a folder move parked under a negative placeholder UID. A POP3 row stays:
/// it may be the only copy of the message, and no sync would bring it back.
fn remove_move_placeholder(
    conn: &rusqlite::Connection,
    account_id: &str,
    folder_path: &str,
    message_id: &str,
) -> Result<()> {
    conn.execute(
        "DELETE FROM emails WHERE account_id = ?1 AND message_id = ?2 AND uid < 0
           AND folder_id = (SELECT id FROM folders WHERE account_id = ?1 AND path = ?3)
           AND NOT EXISTS (SELECT 1 FROM pop3_messages p
                            WHERE p.account_id = emails.account_id AND p.uidl = emails.remote_id)",
        rusqlite::params![account_id, message_id, folder_path],
    )?;
    Ok(())
}

pub(super) async fn flush(ctx: &crate::state::AppCtx, account: &str) -> Result<usize> {
    let guard = super::super::calendar_api::calendar_replay::lock(ctx, account).await?;
    let pool = ctx.pool.clone();
    let key = ctx.credential_key;
    let account = account.to_owned();
    tokio::task::spawn_blocking(move || {
        let _guard = guard;
        let rows = {
            let conn = lease(&pool)?;
            if let Err(error) = offline_queue::prune_dead_letters(&conn, &account) {
                log::warn!("[mail-ffi] dead-letter prune failed for {account}: {error}");
            }
            offline_queue::list_deliverable_mail_mutations(&conn, &account)?
        };
        let batch: Vec<_> = rows.into_iter().take(FLUSH_BATCH).collect();
        let outcomes = deliver_batch(&pool, &key, &batch)?;
        let mut delivered = 0;
        let mut discarded = 0;
        let mut errors = Vec::new();
        for (row, outcome) in batch.iter().zip(outcomes) {
            match outcome {
                Outcome::Delivered => delivered += 1,
                Outcome::Discarded(_) => discarded += 1,
                Outcome::Retained(error) => errors.push(format!("{}: {error}", row.id)),
                Outcome::Unreachable(error) => {
                    // Every other row needs the same server: stop here and
                    // retry the whole queue later, uncounted.
                    errors.push(format!("{}: {error}", row.id));
                    break;
                }
            }
        }
        if delivered + discarded > 0 {
            crate::ffi::emit_pending_mutations_event(&account, "flushed");
        }
        if !errors.is_empty() {
            return Err(MailFfiError::Internal(format!(
                "Pending mail delivery failed: {}",
                errors.join("; ")
            )));
        }
        Ok(delivered)
    })
    .await
    .map_err(|e| MailFfiError::Internal(format!("mail replay task: {e}")))?
}

#[cfg(test)]
#[path = "mail_replay_tests.rs"]
mod tests;
