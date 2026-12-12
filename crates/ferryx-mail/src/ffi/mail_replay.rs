//! Epoch-checked delivery of durable IMAP mutation intents.
//!
//! Every database step runs in its own short lease of the shared connection;
//! credential refresh, the IMAP connect and the mutation itself run with no
//! lease held (B6).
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
use crate::account::{connect_imap_with_retry_pooled, resolve_account_auth_pooled, safe_logout};
use crate::error::{MailFfiError, Result};
use ferryx_mail_core::db::SqlitePool;
use ferryx_mail_core::error::AppError;
use ferryx_mail_core::services::offline_queue::{self, MutationFailure, PendingMutation};

/// How many intents one flush delivers per account.
const FLUSH_BATCH: usize = 50;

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
pub(super) fn deliver(pool: &SqlitePool, key: &[u8; 32], mutation: &PendingMutation) -> Result<Outcome> {
    match attempt(pool, key, mutation) {
        Ok(adopted) => {
            let conn = lease(pool)?;
            if let Some((target, message_id, uid)) = adopted {
                adopt_resolved_uid(&conn, &mutation.account_id, &target, &message_id, uid)?;
            }
            offline_queue::remove_mutation(&conn, &mutation.id)?;
            Ok(Outcome::Delivered)
        }
        Err(Failure::Unreachable(error)) => Ok(Outcome::Unreachable(error)),
        Err(Failure::Counted(error)) => {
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
        Err(Failure::Permanent(message)) => {
            {
                let conn = lease(pool)?;
                offline_queue::record_mutation_failure(&conn, &mutation.id, &message, true)?;
            }
            discard(pool, mutation, &message, false)?;
            Ok(Outcome::Discarded(message))
        }
        Err(Failure::EpochChanged(message)) => {
            discard(pool, mutation, &message, true)?;
            Ok(Outcome::Discarded(message))
        }
    }
}

/// [`deliver`] for callers that only need success or the reason it did not
/// happen. A discarded intent is reported by event, not as an error.
pub(super) fn deliver_and_ack(pool: &SqlitePool, key: &[u8; 32], mutation: &PendingMutation) -> Result<()> {
    match deliver(pool, key, mutation)? {
        Outcome::Delivered | Outcome::Discarded(_) => Ok(()),
        Outcome::Unreachable(error) | Outcome::Retained(error) => Err(error),
    }
}

fn payload(mutation: &PendingMutation) -> serde_json::Value {
    mutation
        .payload_json
        .as_deref()
        .and_then(|raw| serde_json::from_str(raw).ok())
        .unwrap_or_else(|| serde_json::json!({}))
}

/// Runs the intent against the server. On success returns the UID a moved
/// message now has in its target mailbox, when the server reported one.
fn attempt(
    pool: &SqlitePool,
    key: &[u8; 32],
    mutation: &PendingMutation,
) -> std::result::Result<Option<(String, String, u32)>, Failure> {
    let payload = payload(mutation);
    let message_id = payload.get("message_id").and_then(|v| v.as_str()).map(str::to_string);
    let Some(epoch) = payload.get("uid_validity").and_then(|v| v.as_u64())
        .and_then(|v| u32::try_from(v).ok()).filter(|v| *v != 0)
    else {
        return Err(Failure::Permanent("mail mutation has no valid UIDVALIDITY".into()));
    };
    let stored_uid = mutation.email_uid.and_then(|v| u32::try_from(v).ok()).filter(|v| *v != 0);
    let Some(folder) = mutation.folder_path.clone() else {
        return Err(Failure::Permanent("mail mutation has no mailbox".into()));
    };
    // Validate addressability before opening a connection so a mutation that can
    // never name its server copy fails fast instead of holding an IMAP session.
    if stored_uid.is_none() && message_id.is_none() {
        return Err(Failure::Permanent("mail mutation has no valid UID".into()));
    }
    let local_epoch: Option<i64> = {
        let conn = lease(pool).map_err(Failure::Unreachable)?;
        conn.query_row(
            "SELECT uid_validity FROM folders WHERE account_id = ?1 AND path = ?2",
            rusqlite::params![mutation.account_id, folder],
            |row| row.get(0),
        )
        .map(Some)
        .or_else(|err| match err {
            rusqlite::Error::QueryReturnedNoRows => Ok(None),
            other => Err(other),
        })
        .map_err(|e| Failure::Unreachable(e.into()))?
    };
    match local_epoch {
        None => return Err(Failure::Permanent(format!("mailbox {folder} no longer exists"))),
        // Sync already saw the mailbox reset: the queued UID names another message.
        Some(local) if local != 0 && local != i64::from(epoch) => {
            return Err(Failure::EpochChanged(format!("mailbox {folder} was reset (UIDVALIDITY changed)")));
        }
        Some(_) => {}
    }

    let mut resolved = resolve_account_auth_pooled(pool, key, &mutation.account_id)
        .map_err(Failure::Unreachable)?;
    let mut client = connect_imap_with_retry_pooled(pool, key, &mut resolved)
        .map_err(Failure::Unreachable)?;
    let outcome = (|| -> std::result::Result<Option<(String, String, u32)>, Failure> {
        client.validate_uid_validity(&folder, epoch).map_err(|error| match error {
            AppError::Validation(message) => Failure::EpochChanged(message),
            other => Failure::Counted(other.into()),
        })?;
        let uid = match stored_uid {
            Some(uid) => uid,
            None => {
                let message_id = message_id.as_deref().unwrap_or_default();
                client.find_uid_by_message_id(&folder, message_id).map_err(classify)?
                    .ok_or_else(|| Failure::Counted(MailFfiError::Internal("mail mutation UID is not resolvable yet".into())))?
            }
        };
        let mut adopted = None;
        match mutation.mutation_type.as_str() {
            "mark_read" => client.set_flags(&folder, uid, "\\Seen").map_err(classify)?,
            "mark_unread" => client.remove_flags(&folder, uid, "\\Seen").map_err(classify)?,
            "star" => client.set_flags(&folder, uid, "\\Flagged").map_err(classify)?,
            "unstar" => client.remove_flags(&folder, uid, "\\Flagged").map_err(classify)?,
            "delete" => client.delete_email(&folder, uid).map_err(classify)?,
            "move" => {
                let target = mutation.target_folder.clone()
                    .ok_or_else(|| Failure::Permanent("move has no target mailbox".into()))?;
                client.move_email(&folder, uid, &target).map_err(classify)?;
                if let Some(message_id) = message_id.as_deref() {
                    // The move already happened; failing to learn the new UID
                    // only delays adoption until the next sync.
                    if let Ok(Some(moved)) = client.find_uid_by_message_id(&target, message_id) {
                        adopted = Some((target, message_id.to_string(), moved));
                    }
                }
            }
            _ => return Err(Failure::Permanent("unsupported mail mutation".into())),
        }
        Ok(adopted)
    })();
    safe_logout(client);
    outcome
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
    let message_id = payload(mutation).get("message_id").and_then(|v| v.as_str()).map(str::to_string);
    let email_ids = {
        let conn = lease(pool)?;
        let ids = affected_email_ids(&conn, mutation, message_id.as_deref())?;
        if drop {
            offline_queue::remove_mutation(&conn, &mutation.id)?;
        }
        if mutation.mutation_type == "move" {
            // The local row sits in the target under a placeholder UID that no
            // sync will ever adopt. Removing it lets the next sync show the
            // message wherever the server actually holds it.
            if let (Some(target), Some(message_id)) = (mutation.target_folder.as_deref(), message_id.as_deref()) {
                conn.execute(
                    "DELETE FROM emails WHERE account_id = ?1 AND message_id = ?2 AND uid < 0
                       AND folder_id = (SELECT id FROM folders WHERE account_id = ?1 AND path = ?3)",
                    rusqlite::params![mutation.account_id, message_id, target],
                )?;
            }
        }
        ids
    };
    log::warn!(
        "[mail-ffi] {} intent {} for {} discarded: {error}",
        mutation.mutation_type, mutation.id, mutation.account_id
    );
    emit_mutation_failed(&mutation.account_id, &mutation.mutation_type, &email_ids, error);
    Ok(())
}

fn affected_email_ids(
    conn: &rusqlite::Connection,
    mutation: &PendingMutation,
    message_id: Option<&str>,
) -> Result<Vec<String>> {
    let mut ids = Vec::new();
    if let (Some(uid), Some(folder)) = (mutation.email_uid.filter(|uid| *uid != 0), mutation.folder_path.as_deref()) {
        let mut statement = conn.prepare(
            "SELECT e.id FROM emails e JOIN folders f ON f.id = e.folder_id
              WHERE e.account_id = ?1 AND f.path = ?2 AND e.uid = ?3",
        )?;
        let rows = statement.query_map(rusqlite::params![mutation.account_id, folder, uid], |row| row.get::<_, String>(0))?;
        ids.extend(rows.filter_map(std::result::Result::ok));
    }
    if let Some(message_id) = message_id.filter(|value| !value.is_empty()) {
        let mut statement = conn.prepare("SELECT id FROM emails WHERE account_id = ?1 AND message_id = ?2")?;
        let rows = statement.query_map(rusqlite::params![mutation.account_id, message_id], |row| row.get::<_, String>(0))?;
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
    uid: u32,
) -> Result<()> {
    conn.execute(
        "UPDATE emails SET uid = ?1 WHERE account_id = ?2 AND message_id = ?3 AND uid < 0
           AND folder_id = (SELECT id FROM folders WHERE account_id = ?2 AND path = ?4)",
        rusqlite::params![i64::from(uid), account_id, message_id, folder_path],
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
        let mut delivered = 0;
        let mut discarded = 0;
        let mut errors = Vec::new();
        for row in rows.into_iter().take(FLUSH_BATCH) {
            match deliver(&pool, &key, &row)? {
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
            return Err(MailFfiError::Internal(format!("Pending mail delivery failed: {}", errors.join("; "))));
        }
        Ok(delivered)
    }).await.map_err(|e| MailFfiError::Internal(format!("mail replay task: {e}")))?
}
