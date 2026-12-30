// Copyright 2026 Maho Browser. All rights reserved.

use std::collections::BTreeMap;
use std::ffi::c_void;
use std::os::raw::c_char;

use rusqlite::OptionalExtension;
use serde_json::json;

use crate::account::{connect_mailbox, safe_logout};
use crate::error::{MailFfiError, Result};
use ferryx_mail_core::mailbox::{MailboxBackend, MessageFlag, MessageRef};

use super::read_api::{accept_read, accept_read_call, blocking_json, MahoMailReadCallback};
use super::{c_string, non_empty};

#[path = "mail_replay.rs"]
mod mail_replay;

#[cfg(test)]
#[path = "mutation_review_tests.rs"]
mod mutation_review_tests;

#[cfg(test)]
#[path = "delete_semantics_tests.rs"]
mod delete_semantics_tests;

#[cfg(test)]
#[path = "memory_thread_batch_tests.rs"]
mod memory_thread_batch_tests;

/// Wire code of the refusal a plain delete returns when the account has no
/// Trash folder: deleting would erase the message on the server for good, so
/// the UI must ask and then call `PermanentDeleteEmail` /
/// `BatchPermanentDelete` (B10).
pub(crate) const MAIL_NO_TRASH: &str = "MAIL_NO_TRASH";

fn no_trash_error() -> MailFfiError {
    MailFfiError::Core(ferryx_mail_core::error::AppError::Validation(format!(
        "{MAIL_NO_TRASH}: this account has no Trash folder, so deleting would erase the message permanently; confirm and use PermanentDeleteEmail"
    )))
}

fn lease(ctx: &crate::state::AppCtx) -> Result<ferryx_mail_core::db::DbConnection<'_>> {
    ctx.pool
        .get()
        .map_err(|e| MailFfiError::Pool(e.to_string()))
}

/// Flag operations that cancel each other: queueing one drops a still-pending
/// opposite so a later replay cannot undo the newer intent.
fn opposite_flag_op(kind: &str) -> Option<&'static str> {
    match kind {
        "mark_read" => Some("mark_unread"),
        "mark_unread" => Some("mark_read"),
        "star" => Some("unstar"),
        "unstar" => Some("star"),
        _ => None,
    }
}

/// Persists one server intent inside the caller's transaction and returns the
/// queued row, so the caller can deliver it once the transaction committed and
/// the connection lease is released.
fn queue_intent(
    conn: &rusqlite::Connection,
    account_id: &str,
    uid: i64,
    folder_path: &str,
    kind: &str,
    target_path: Option<&str>,
    extra: Option<&serde_json::Value>,
) -> Result<ferryx_mail_core::services::offline_queue::PendingMutation> {
    if let Some(opposite) = opposite_flag_op(kind) {
        conn.execute(
            "DELETE FROM pending_mutations WHERE account_id = ?1 AND folder_path = ?2 AND email_uid = ?3
               AND mutation_type = ?4 AND calendar_event_id IS NULL",
            rusqlite::params![account_id, folder_path, uid, opposite],
        )?;
    }
    Ok(
        ferryx_mail_core::services::offline_queue::queue_mutation_with_payload_returning(
            conn,
            account_id,
            uid,
            folder_path,
            kind,
            target_path,
            extra,
        )?,
    )
}

/// Delivers intents queued by a committed transaction. Runs with no lease
/// held, opening one IMAP session per account; whatever does not go through
/// stays queued for the next flush.
fn deliver_queued(
    ctx: &crate::state::AppCtx,
    queued: &[ferryx_mail_core::services::offline_queue::PendingMutation],
) {
    if queued.is_empty() {
        return;
    }
    let mut retained = std::collections::BTreeSet::new();
    match mail_replay::deliver_batch(&ctx.pool, &ctx.credential_key, queued) {
        Ok(outcomes) => {
            for (pending, outcome) in queued.iter().zip(outcomes) {
                match outcome {
                    mail_replay::Outcome::Delivered | mail_replay::Outcome::Discarded(_) => {}
                    mail_replay::Outcome::Unreachable(error)
                    | mail_replay::Outcome::Retained(error) => {
                        log::warn!(
                            "{} retained for retry ({}): {error}",
                            pending.mutation_type,
                            pending.id
                        );
                        retained.insert(pending.account_id.as_str());
                    }
                }
            }
        }
        Err(error) => {
            log::warn!("batched mail delivery store error; mutations retained for retry: {error}");
            for pending in queued {
                retained.insert(pending.account_id.as_str());
            }
        }
    }
    for account_id in retained {
        crate::ffi::emit_pending_mutations_event(account_id, "queued");
    }
}

/// Applies a local flag change and records its server intent in one
/// transaction, then delivers the intent with the connection released (B6).
fn apply_flag_change(
    ctx: &crate::state::AppCtx,
    email_ids: &[String],
    change: impl Fn(&rusqlite::Connection, &str) -> Result<&'static str>,
) -> Result<()> {
    let queued = {
        let conn = lease(ctx)?;
        let transaction = conn.unchecked_transaction()?;
        let mut queued = Vec::new();
        for email_id in email_ids {
            let tx: &rusqlite::Connection = &transaction;
            let kind = change(tx, email_id)?;
            if let Some((account_id, folder_path, uid)) =
                get_email_imap_info(&transaction, email_id)?
            {
                queued.push(queue_intent(
                    &transaction,
                    &account_id,
                    i64::from(uid),
                    &folder_path,
                    kind,
                    None,
                    None,
                )?);
            }
        }
        transaction.commit()?;
        queued
    };
    deliver_queued(ctx, &queued);
    crate::ffi::emit_unread_changed_for_ctx(ctx);
    Ok(())
}

fn mark_read_change(conn: &rusqlite::Connection, email_id: &str) -> Result<&'static str> {
    ferryx_mail_core::services::email::mark_read(conn, email_id)?;
    Ok("mark_read")
}

fn mark_unread_change(conn: &rusqlite::Connection, email_id: &str) -> Result<&'static str> {
    ferryx_mail_core::services::email::mark_unread(conn, email_id)?;
    Ok("mark_unread")
}

fn toggle_star_change(conn: &rusqlite::Connection, email_id: &str) -> Result<&'static str> {
    ferryx_mail_core::services::email::toggle_star(conn, email_id)?;
    let is_starred: bool = conn
        .query_row(
            "SELECT is_starred FROM emails WHERE id = ?1",
            [email_id],
            |row| row.get(0),
        )
        .map_err(|e| MailFfiError::Core(ferryx_mail_core::error::AppError::Database(e)))?;
    Ok(if is_starred { "star" } else { "unstar" })
}

fn get_email_imap_info(
    conn: &rusqlite::Connection,
    email_id: &str,
) -> Result<Option<(String, String, u32)>> {
    let result = conn.query_row(
        "SELECT e.account_id, f.path, e.uid FROM emails e JOIN folders f ON e.folder_id = f.id AND e.account_id = f.account_id WHERE e.id = ?1",
        [email_id],
        |row| {
            let account_id: String = row.get(0)?;
            let folder_path: String = row.get(1)?;
            let uid: Option<i64> = row.get(2)?;
            Ok((account_id, folder_path, uid))
        },
    ).map_err(|e| MailFfiError::Core(ferryx_mail_core::error::AppError::Database(e)))?;

    match result.2 {
        Some(uid) if uid > 0 => {
            let uid = u32::try_from(uid)
                .map_err(|_| MailFfiError::InvalidArg("email UID exceeds IMAP range"))?;
            Ok(Some((result.0, result.1, uid)))
        }
        _ => Ok(None),
    }
}

#[no_mangle]
pub extern "C" fn MahoMailMarkRead(
    email_id: *const c_char,
    callback: MahoMailReadCallback,
    user_data: *mut c_void,
) -> bool {
    accept_read_call(move || {
        let Ok(email_id) = non_empty(email_id, "email_id") else {
            return false;
        };
        accept_read(callback, user_data, move |ctx| {
            blocking_json(move || {
                apply_flag_change(&ctx, std::slice::from_ref(&email_id), mark_read_change)?;
                Ok("{}".to_string())
            })
        })
    })
}

#[no_mangle]
pub extern "C" fn MahoMailMarkUnread(
    email_id: *const c_char,
    callback: MahoMailReadCallback,
    user_data: *mut c_void,
) -> bool {
    accept_read_call(move || {
        let Ok(email_id) = non_empty(email_id, "email_id") else {
            return false;
        };
        accept_read(callback, user_data, move |ctx| {
            blocking_json(move || {
                apply_flag_change(&ctx, std::slice::from_ref(&email_id), mark_unread_change)?;
                Ok("{}".to_string())
            })
        })
    })
}

/// UID STORE chunk size for batch flag mutations (design U10 bound).
const MAIL_BATCH_STORE_CHUNK: usize = 500;

/// Grouped/batched mark-read (design U10): one database lease applies local
/// flags, recounts each touched folder once, and persists the outbox before
/// any network attempt; the pool connection is released before IMAP waits;
/// one authenticated session per account selects each folder once and issues
/// UID STORE chunks of at most 500 UIDs; a short second lease acknowledges
/// only this batch's outbox entries for groups whose remote STORE succeeded,
/// leaving failed groups' retry records (and any newer opposite operations)
/// untouched.
#[no_mangle]
pub extern "C" fn MahoMailBatchMarkRead(
    request_json: *const c_char,
    callback: MahoMailReadCallback,
    user_data: *mut c_void,
) -> bool {
    accept_read_call(move || {
        // Synchronous argument validation: reject malformed requests without
        // ever invoking the callback.
        let Ok(raw) = c_string(request_json, "request_json") else {
            return false;
        };
        let Ok(parsed) = serde_json::from_str::<serde_json::Value>(&raw) else {
            return false;
        };
        let Some(id_values) = parsed.get("email_ids").and_then(|v| v.as_array()) else {
            return false;
        };
        let mut email_ids: Vec<String> = id_values
            .iter()
            .filter_map(|value| value.as_str().map(str::to_string))
            .collect();
        if email_ids.is_empty() {
            return false;
        }
        // Deduplicate requested ids by identity before any work.
        email_ids.sort();
        email_ids.dedup();
        accept_read(callback, user_data, move |ctx| {
            blocking_json(move || batch_mark_read_impl(&ctx, email_ids))
        })
    })
}

struct BatchFolderGroup {
    messages: Vec<MessageRef>,
    epoch: u32,
}

fn batch_mark_read_impl(
    ctx: &crate::state::AppCtx,
    email_ids: Vec<String>,
) -> Result<serde_json::Value> {
    // ---------- Phase A: one short database lease ----------
    struct PlannedEmail {
        account_id: String,
        folder_path: String,
        uid: u32,
        remote_id: Option<String>,
        epoch: u32,
        folder_id: String,
    }

    // account_id -> folder_path -> grouped uids; plus this batch's outbox ids.
    let (groups, outbox_ids_by_account) = {
        let conn = ctx
            .pool
            .get()
            .map_err(|e| MailFfiError::Pool(e.to_string()))?;

        // Resolve every requested id before any mutation; missing ids fail the
        // whole batch with the established not-found error.
        let mut planned: Vec<PlannedEmail> = Vec::with_capacity(email_ids.len());
        for email_id in &email_ids {
            let Some((account_id, folder_path, uid)) = get_email_imap_info(&conn, email_id)? else {
                return Err(MailFfiError::Core(
                    ferryx_mail_core::error::AppError::NotFound(format!(
                        "Email {email_id} not found"
                    )),
                ));
            };
            let (epoch, folder_id) = conn.query_row(
                "SELECT uid_validity, id FROM folders WHERE account_id=?1 AND path=?2",
                rusqlite::params![account_id, folder_path],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?;
            let remote_id = conn.query_row(
                "SELECT remote_id FROM emails WHERE id=?1",
                [email_id],
                |row| row.get(0),
            )?;
            planned.push(PlannedEmail {
                account_id,
                folder_path,
                uid,
                remote_id,
                epoch,
                folder_id,
            });
        }

        let transaction = conn.unchecked_transaction()?;
        let conn = &transaction;

        // Bound SQLite parameters as well as the later UID STORE command.
        for chunk in email_ids.chunks(MAIL_BATCH_STORE_CHUNK) {
            let placeholders = vec!["?"; chunk.len()].join(", ");
            conn.execute(
                &format!("UPDATE emails SET is_read=1 WHERE id IN ({placeholders})"),
                rusqlite::params_from_iter(chunk.iter()),
            )?;
        }
        let folders: std::collections::BTreeSet<_> =
            planned.iter().map(|email| &email.folder_id).collect();
        for folder in folders {
            conn.execute("UPDATE folders SET unread_count=(SELECT COUNT(*) FROM emails WHERE folder_id=?1 AND is_read=0),
                reconciliation_version=reconciliation_version+1 WHERE id=?1", [folder])?;
        }

        // Persist outbox entries BEFORE network attempts; deduplicated by
        // existing mutation identity (INSERT OR REPLACE in the queue).
        for email in &planned {
            ferryx_mail_core::services::offline_queue::queue_mutation(
                conn,
                &email.account_id,
                i64::from(email.uid),
                &email.folder_path,
                "mark_read",
                None,
            )?;
        }
        // Capture the ids this batch owns so a successful group acknowledges
        // exactly its own generation and never a newer opposite operation.
        let mut outbox_ids_by_account: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for email in &planned {
            let id: String = conn.query_row(
                "SELECT id FROM pending_mutations \
                 WHERE account_id = ?1 AND email_uid = ?2 AND folder_path = ?3 AND mutation_type = 'mark_read' \
                 LIMIT 1",
                rusqlite::params![email.account_id, i64::from(email.uid), email.folder_path],
                |row| row.get(0),
            )?;
            outbox_ids_by_account
                .entry(email.account_id.clone())
                .or_default()
                .push(id);
        }

        // Group uids by account then folder path.
        let mut groups: BTreeMap<String, BTreeMap<String, BatchFolderGroup>> = BTreeMap::new();
        for email in &planned {
            groups
                .entry(email.account_id.clone())
                .or_default()
                .entry(email.folder_path.clone())
                .or_insert_with(|| BatchFolderGroup {
                    messages: Vec::new(),
                    epoch: email.epoch,
                })
                .messages
                .push(MessageRef {
                    uid: email.uid,
                    remote_id: email.remote_id.clone(),
                });
        }

        transaction.commit()?;
        (groups, outbox_ids_by_account)
    };
    // The pool connection is released here — before any credential/network wait.
    // Credentials resolve after it: an OAuth2 refresh is an HTTP round trip and
    // takes its own short leases only to read and to store the rotated token.
    let mut resolved_by_account = BTreeMap::new();
    for account_id in groups.keys() {
        match crate::account::resolve_account_auth_pooled(
            &ctx.pool,
            &ctx.credential_key,
            account_id,
        ) {
            Ok(resolved) => {
                resolved_by_account.insert(account_id.clone(), resolved);
            }
            Err(error) => {
                log::warn!("batch mark-read for {account_id} stays queued: {error}");
            }
        }
    }

    // ---------- Phase B: network per account ----------
    let mut succeeded_accounts: Vec<String> = Vec::new();
    for (account_id, folders) in &groups {
        let Some(resolved) = resolved_by_account.get(account_id) else {
            continue;
        };
        let mut group_ok = true;
        match connect_mailbox(resolved) {
            Ok(mut client) => {
                'folders: for (folder_path, group) in folders {
                    if client.validate_epoch(folder_path, group.epoch).is_err() {
                        group_ok = false;
                        break;
                    }
                    for chunk in group.messages.chunks(MAIL_BATCH_STORE_CHUNK) {
                        if client
                            .set_flag(folder_path, chunk, MessageFlag::Seen, true)
                            .is_err()
                        {
                            group_ok = false;
                            break 'folders;
                        }
                    }
                }
                safe_logout(client);
            }
            Err(_) => {
                group_ok = false;
            }
        }
        if group_ok {
            succeeded_accounts.push(account_id.clone());
        }
    }

    for account_id in groups
        .keys()
        .filter(|account_id| !succeeded_accounts.contains(account_id))
    {
        crate::ffi::emit_pending_mutations_event(account_id, "queued");
    }

    // ---------- Phase C: short lease acknowledging only succeeded groups ----------
    if !succeeded_accounts.is_empty() {
        let conn = ctx
            .pool
            .get()
            .map_err(|e| MailFfiError::Pool(e.to_string()))?;
        let tx = conn.unchecked_transaction()?;
        for account_id in &succeeded_accounts {
            if let Some(ids) = outbox_ids_by_account.get(account_id) {
                for id in ids {
                    ferryx_mail_core::services::offline_queue::remove_mutation(&tx, id)?;
                }
            }
        }
        tx.commit()?;
    }

    crate::ffi::emit_unread_changed_for_ctx(ctx);
    Ok(json!({ "batched": true }))
}

#[no_mangle]
pub extern "C" fn MahoMailToggleStar(
    email_id: *const c_char,
    callback: MahoMailReadCallback,
    user_data: *mut c_void,
) -> bool {
    accept_read_call(move || {
        let Ok(email_id) = non_empty(email_id, "email_id") else {
            return false;
        };
        accept_read(callback, user_data, move |ctx| {
            blocking_json(move || {
                apply_flag_change(&ctx, std::slice::from_ref(&email_id), toggle_star_change)?;
                Ok("{}".to_string())
            })
        })
    })
}

fn trash_folder_for(conn: &rusqlite::Connection, email_id: &str) -> Result<Option<String>> {
    let (account_id, folder_id): (String, String) = conn.query_row(
        "SELECT account_id, folder_id FROM emails WHERE id = ?1",
        [email_id],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    let trash: Option<String> = conn
        .query_row(
            "SELECT id FROM folders WHERE account_id = ?1 AND folder_type = 'trash' LIMIT 1",
            [&account_id],
            |row| row.get(0),
        )
        .optional()?;
    Ok(trash.filter(|id| id != &folder_id))
}

/// (account_id, folder_path, uid, message_id) of a stored email.
type EmailLocation = (String, String, i64, Option<String>);

/// The row's IMAP identity plus the Message-ID that can stand in for a UID the
/// local row does not have yet: a folder move parks a negative placeholder UID
/// on the row until the next sync learns the real one.
fn get_email_location(
    conn: &rusqlite::Connection,
    email_id: &str,
) -> Result<Option<EmailLocation>> {
    let row = conn
        .query_row(
            "SELECT e.account_id, f.path, e.uid, e.message_id FROM emails e JOIN folders f ON e.folder_id = f.id AND e.account_id = f.account_id WHERE e.id = ?1",
            [email_id],
            |row| {
                let account_id: String = row.get(0)?;
                let folder_path: String = row.get(1)?;
                let uid: Option<i64> = row.get(2)?;
                let message_id: Option<String> = row.get(3)?;
                Ok((account_id, folder_path, uid, message_id))
            },
        )
        .optional()
        .map_err(|e| MailFfiError::Core(ferryx_mail_core::error::AppError::Database(e)))?;
    let Some((account_id, folder_path, uid, message_id)) = row else {
        return Ok(None);
    };
    let Some(uid) = uid else { return Ok(None) };
    let message_id = message_id.filter(|value| !value.is_empty());
    // uid > 0 names the server copy directly; uid < 0 is the placeholder a
    // folder move parks on the row, addressable only through its Message-ID.
    // uid = 0 means the row never had a server copy at all.
    let addressable = uid > 0 || (uid < 0 && message_id.is_some());
    if !addressable {
        return Ok(None);
    }
    Ok(Some((account_id, folder_path, uid, message_id)))
}

/// Where a plain delete sends a message.
#[derive(Debug, Clone, PartialEq, Eq)]
enum DeleteTarget {
    /// Move into this Trash folder id.
    Trash(String),
    /// The message already is in Trash: deleting it again is the explicit,
    /// permanent removal the user asked for.
    AlreadyInTrash,
    /// No Trash folder is known for the account.
    NoTrash,
}

fn delete_target(conn: &rusqlite::Connection, email_id: &str) -> Result<DeleteTarget> {
    if let Some(trash) = trash_folder_for(conn, email_id)? {
        return Ok(DeleteTarget::Trash(trash));
    }
    let own_type: Option<String> = conn
        .query_row(
            "SELECT f.folder_type FROM emails e JOIN folders f ON f.id = e.folder_id WHERE e.id = ?1",
            [email_id],
            |row| row.get(0),
        )
        .optional()?;
    Ok(if own_type.as_deref() == Some("trash") {
        DeleteTarget::AlreadyInTrash
    } else {
        DeleteTarget::NoTrash
    })
}

/// How [`mutate_location`] treats a message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Relocation<'a> {
    /// Move to this folder id.
    MoveTo(&'a str),
    /// Move to Trash; permanent only when already in Trash. Refused with
    /// [`MAIL_NO_TRASH`] when the account has no Trash folder.
    Delete,
    /// Remove for good (UID EXPUNGE), after the user confirmed.
    PermanentDelete,
}

fn ensure_trash_for_all_in_tx(conn: &rusqlite::Connection, email_ids: &[String]) -> Result<()> {
    for email_id in email_ids {
        if delete_target(conn, email_id)? == DeleteTarget::NoTrash {
            return Err(no_trash_error());
        }
    }
    Ok(())
}

/// Refuses a plain delete of any of `email_ids` that would turn into a
/// permanent one, before anything is changed.
#[cfg(test)]
fn ensure_trash_for_all(ctx: &crate::state::AppCtx, email_ids: &[String]) -> Result<()> {
    let conn = lease(ctx)?;
    ensure_trash_for_all_in_tx(&conn, email_ids)
}

fn stage_location_mutation(
    tx: &rusqlite::Connection,
    email_id: &str,
    relocation: Relocation<'_>,
    touched_folders: &mut std::collections::HashSet<String>,
) -> Result<Option<ferryx_mail_core::services::offline_queue::PendingMutation>> {
    let location = get_email_location(tx, email_id)?;
    let target = match relocation {
        Relocation::MoveTo(id) => Some(id.to_string()),
        Relocation::PermanentDelete => None,
        Relocation::Delete => match delete_target(tx, email_id)? {
            DeleteTarget::Trash(id) => Some(id),
            DeleteTarget::AlreadyInTrash => None,
            DeleteTarget::NoTrash => return Err(no_trash_error()),
        },
    };
    let target_path = target
        .as_deref()
        .map(|id| {
            tx.query_row("SELECT path FROM folders WHERE id=?1", [id], |r| {
                r.get::<_, String>(0)
            })
        })
        .transpose()?;
    let kind = if target.is_some() { "move" } else { "delete" };
    let pending = if let Some((account, folder, uid, message_id)) = location {
        let extra = message_id
            .as_deref()
            .map(|value| json!({ "message_id": value }));
        Some(queue_intent(
            tx,
            &account,
            uid,
            &folder,
            kind,
            target_path.as_deref(),
            extra.as_ref(),
        )?)
    } else {
        None
    };
    if let Some(target) = target {
        let [old_folder_id, target_folder_id] =
            ferryx_mail_core::services::email::move_email_no_recount(tx, email_id, &target)?;
        touched_folders.insert(old_folder_id);
        touched_folders.insert(target_folder_id);
    } else {
        let folder_id = ferryx_mail_core::services::email::delete_email_no_recount(tx, email_id)?;
        touched_folders.insert(folder_id);
    }
    Ok(pending)
}

fn mutate_locations(
    ctx: &crate::state::AppCtx,
    email_ids: &[String],
    relocation: Relocation<'_>,
) -> Result<()> {
    if email_ids.is_empty() {
        return Ok(());
    }
    let queued = {
        let conn = lease(ctx)?;
        let tx = conn.unchecked_transaction()?;
        if matches!(relocation, Relocation::Delete) {
            ensure_trash_for_all_in_tx(&tx, email_ids)?;
        }
        let mut queued = Vec::with_capacity(email_ids.len());
        let mut touched_folders = std::collections::HashSet::new();
        for email_id in email_ids {
            if let Some(pending) =
                stage_location_mutation(&tx, email_id, relocation, &mut touched_folders)?
            {
                queued.push(pending);
            }
        }
        for folder_id in touched_folders {
            ferryx_mail_core::services::email::recount_folder(&tx, &folder_id)?;
        }
        tx.commit()?;
        queued
    };
    // The lease is released: delivery resolves credentials and talks IMAP once per account.
    if !queued.is_empty() {
        deliver_queued(ctx, &queued);
    }
    crate::ffi::emit_unread_changed_for_ctx(ctx);
    Ok(())
}

fn mutate_location(
    ctx: &crate::state::AppCtx,
    email_id: &str,
    relocation: Relocation<'_>,
) -> Result<()> {
    mutate_locations(ctx, &[email_id.to_string()], relocation)
}

/// Moves the message to Trash. When the account has no Trash folder the call
/// fails with [`MAIL_NO_TRASH`] and changes nothing; the UI then asks and calls
/// [`MahoMailPermanentDeleteEmail`].
#[no_mangle]
pub extern "C" fn MahoMailDeleteEmail(
    email_id: *const c_char,
    callback: MahoMailReadCallback,
    user_data: *mut c_void,
) -> bool {
    accept_read_call(move || {
        let Ok(email_id) = non_empty(email_id, "email_id") else {
            return false;
        };
        accept_read(callback, user_data, move |ctx| {
            blocking_json(move || {
                mutate_location(&ctx, &email_id, Relocation::Delete)?;
                Ok("{}".to_string())
            })
        })
    })
}

/// Removes the message for good (UID EXPUNGE on the server), whatever folder
/// it is in. Only for after the user confirmed a permanent delete.
#[no_mangle]
pub extern "C" fn MahoMailPermanentDeleteEmail(
    email_id: *const c_char,
    callback: MahoMailReadCallback,
    user_data: *mut c_void,
) -> bool {
    accept_read_call(move || {
        let Ok(email_id) = non_empty(email_id, "email_id") else {
            return false;
        };
        accept_read(callback, user_data, move |ctx| {
            blocking_json(move || {
                mutate_location(&ctx, &email_id, Relocation::PermanentDelete)?;
                Ok("{}".to_string())
            })
        })
    })
}

#[no_mangle]
pub extern "C" fn MahoMailMoveEmail(
    email_id: *const c_char,
    target_folder_id: *const c_char,
    callback: MahoMailReadCallback,
    user_data: *mut c_void,
) -> bool {
    accept_read_call(move || {
        let Ok(email_id) = non_empty(email_id, "email_id") else {
            return false;
        };
        let Ok(target_folder_id) = non_empty(target_folder_id, "target_folder_id") else {
            return false;
        };
        accept_read(callback, user_data, move |ctx| {
            blocking_json(move || {
                mutate_location(&ctx, &email_id, Relocation::MoveTo(&target_folder_id))?;
                Ok("{}".to_string())
            })
        })
    })
}

#[no_mangle]
pub extern "C" fn MahoMailBatchMarkUnread(
    request_json: *const c_char,
    callback: MahoMailReadCallback,
    user_data: *mut c_void,
) -> bool {
    accept_read_call(move || {
        let Ok(raw) = c_string(request_json, "request_json") else {
            return false;
        };
        #[derive(serde::Deserialize)]
        struct Req {
            email_ids: Vec<String>,
        }
        let Ok(req) = serde_json::from_str::<Req>(&raw) else {
            return false;
        };
        accept_read(callback, user_data, move |ctx| {
            blocking_json(move || {
                apply_flag_change(&ctx, &req.email_ids, mark_unread_change)?;
                Ok("{}".to_string())
            })
        })
    })
}

/// Moves every message to Trash. If any of them has no Trash folder to go to,
/// nothing is changed and the call fails with [`MAIL_NO_TRASH`]; the UI then
/// asks and calls [`MahoMailBatchPermanentDelete`].
#[no_mangle]
pub extern "C" fn MahoMailBatchDelete(
    request_json: *const c_char,
    callback: MahoMailReadCallback,
    user_data: *mut c_void,
) -> bool {
    accept_read_call(move || {
        let Ok(raw) = c_string(request_json, "request_json") else {
            return false;
        };
        #[derive(serde::Deserialize)]
        struct Req {
            email_ids: Vec<String>,
        }
        let Ok(req) = serde_json::from_str::<Req>(&raw) else {
            return false;
        };
        accept_read(callback, user_data, move |ctx| {
            blocking_json(move || {
                mutate_locations(&ctx, &req.email_ids, Relocation::Delete)?;
                Ok("{}".to_string())
            })
        })
    })
}

/// [`MahoMailPermanentDeleteEmail`] for a selection (`{"email_ids":[..]}`).
#[no_mangle]
pub extern "C" fn MahoMailBatchPermanentDelete(
    request_json: *const c_char,
    callback: MahoMailReadCallback,
    user_data: *mut c_void,
) -> bool {
    accept_read_call(move || {
        let Ok(raw) = c_string(request_json, "request_json") else {
            return false;
        };
        #[derive(serde::Deserialize)]
        struct Req {
            email_ids: Vec<String>,
        }
        let Ok(req) = serde_json::from_str::<Req>(&raw) else {
            return false;
        };
        accept_read(callback, user_data, move |ctx| {
            blocking_json(move || {
                mutate_locations(&ctx, &req.email_ids, Relocation::PermanentDelete)?;
                Ok("{}".to_string())
            })
        })
    })
}

#[no_mangle]
pub extern "C" fn MahoMailBatchMove(
    request_json: *const c_char,
    callback: MahoMailReadCallback,
    user_data: *mut c_void,
) -> bool {
    accept_read_call(move || {
        let Ok(raw) = c_string(request_json, "request_json") else {
            return false;
        };
        #[derive(serde::Deserialize)]
        struct Req {
            email_ids: Vec<String>,
            target_folder_id: String,
        }
        let Ok(req) = serde_json::from_str::<Req>(&raw) else {
            return false;
        };
        accept_read(callback, user_data, move |ctx| {
            blocking_json(move || {
                mutate_locations(
                    &ctx,
                    &req.email_ids,
                    Relocation::MoveTo(&req.target_folder_id),
                )?;
                Ok("{}".to_string())
            })
        })
    })
}

#[no_mangle]
pub extern "C" fn MahoMailBatchToggleStar(
    request_json: *const c_char,
    callback: MahoMailReadCallback,
    user_data: *mut c_void,
) -> bool {
    accept_read_call(move || {
        let Ok(raw) = c_string(request_json, "request_json") else {
            return false;
        };
        #[derive(serde::Deserialize)]
        struct Req {
            email_ids: Vec<String>,
        }
        let Ok(req) = serde_json::from_str::<Req>(&raw) else {
            return false;
        };
        accept_read(callback, user_data, move |ctx| {
            blocking_json(move || {
                apply_flag_change(&ctx, &req.email_ids, toggle_star_change)?;
                Ok("{}".to_string())
            })
        })
    })
}

#[no_mangle]
pub extern "C" fn MahoMailSyncFolders(
    account_id: *const c_char,
    callback: MahoMailReadCallback,
    user_data: *mut c_void,
) -> bool {
    accept_read_call(move || {
        let Ok(account_id) = non_empty(account_id, "account_id") else {
            return false;
        };
        accept_read(callback, user_data, move |ctx| {
            Box::pin(async move {
                let count = crate::sync::sync_account_once(ctx, &account_id).await?;
                Ok(format!("{{\"new_messages\":{}}}", count))
            })
        })
    })
}

#[no_mangle]
pub extern "C" fn MahoMailSyncFolder(
    account_id: *const c_char,
    _folder_id: *const c_char,
    callback: MahoMailReadCallback,
    user_data: *mut c_void,
) -> bool {
    MahoMailSyncFolders(account_id, callback, user_data)
}

/// Runs one folder command on the server with no database lease held: the
/// credential lookup and any OAuth2 refresh take their own short leases (B6).
fn remote_folder_op(
    ctx: &crate::state::AppCtx,
    account_id: &str,
    op: impl FnOnce(
        &mut dyn MailboxBackend,
    ) -> std::result::Result<(), ferryx_mail_core::error::AppError>,
) -> Result<()> {
    let mut resolved =
        crate::account::resolve_account_auth_pooled(&ctx.pool, &ctx.credential_key, account_id)?;
    let mut client = crate::account::connect_mailbox_with_retry_pooled(
        &ctx.pool,
        &ctx.credential_key,
        &mut resolved,
    )?;
    let outcome = op(client.as_mut()).map_err(MailFfiError::Core);
    safe_logout(client);
    outcome
}

#[no_mangle]
pub extern "C" fn MahoMailCreateFolder(
    account_id: *const c_char,
    folder_name: *const c_char,
    callback: MahoMailReadCallback,
    user_data: *mut c_void,
) -> bool {
    accept_read_call(move || {
        let Ok(account_id) = non_empty(account_id, "account_id") else {
            return false;
        };
        let Ok(folder_name) = non_empty(folder_name, "folder_name") else {
            return false;
        };
        accept_read(callback, user_data, move |ctx| {
            blocking_json(move || {
                remote_folder_op(&ctx, &account_id, |client| {
                    client.create_folder(&folder_name)
                })?;
                let conn = lease(&ctx)?;
                let id = uuid::Uuid::new_v4().to_string();
                let display_name = folder_name
                    .rsplit_once('/')
                    .or_else(|| folder_name.rsplit_once('.'))
                    .map(|(_, name)| name)
                    .unwrap_or(&folder_name);
                conn.execute(
                    "INSERT OR IGNORE INTO folders (id, account_id, name, path, folder_type, unread_count, total_count)
                     VALUES (?1, ?2, ?3, ?4, 'custom', 0, 0)",
                    rusqlite::params![id, account_id, display_name, folder_name],
                )?;
                Ok("{}".to_string())
            })
        })
    })
}

#[no_mangle]
pub extern "C" fn MahoMailRenameFolder(
    account_id: *const c_char,
    folder_id: *const c_char,
    new_name: *const c_char,
    callback: MahoMailReadCallback,
    user_data: *mut c_void,
) -> bool {
    accept_read_call(move || {
        let Ok(account_id) = non_empty(account_id, "account_id") else {
            return false;
        };
        let Ok(folder_id) = non_empty(folder_id, "folder_id") else {
            return false;
        };
        let Ok(new_name) = non_empty(new_name, "new_name") else {
            return false;
        };
        accept_read(callback, user_data, move |ctx| {
            blocking_json(move || {
                let conn = ctx
                    .pool
                    .get()
                    .map_err(|e| MailFfiError::Pool(e.to_string()))?;
                let (old_path, folder_type): (String, String) = conn
                    .query_row(
                        "SELECT path, folder_type FROM folders WHERE id = ?1 AND account_id = ?2",
                        rusqlite::params![folder_id, account_id],
                        |row| Ok((row.get(0)?, row.get(1)?)),
                    )
                    .map_err(|e| {
                        MailFfiError::Core(ferryx_mail_core::error::AppError::Database(e))
                    })?;

                if folder_type != "custom" {
                    return Err(MailFfiError::Core(
                        ferryx_mail_core::error::AppError::Validation(
                            "Cannot rename system folders".to_string(),
                        ),
                    ));
                }

                let new_path = if let Some((parent, _)) = old_path.rsplit_once('/') {
                    format!("{}/{}", parent, new_name)
                } else if let Some((parent, _)) = old_path.rsplit_once('.') {
                    format!("{}.{}", parent, new_name)
                } else {
                    new_name.clone()
                };

                drop(conn);
                remote_folder_op(&ctx, &account_id, |client| {
                    client.rename_folder(&old_path, &new_path)
                })?;
                let conn = lease(&ctx)?;
                conn.execute(
                    "UPDATE folders SET name = ?1, path = ?2 WHERE id = ?3 AND account_id = ?4",
                    rusqlite::params![new_name, new_path, folder_id, account_id],
                )?;
                conn.execute(
                    "UPDATE folders SET path = REPLACE(path, ?1, ?2) WHERE (path LIKE ?3 OR path LIKE ?4) AND account_id = ?5",
                    rusqlite::params![old_path, new_path, format!("{}/%", old_path), format!("{}.%", old_path), account_id],
                )?;
                Ok("{}".to_string())
            })
        })
    })
}

#[no_mangle]
pub extern "C" fn MahoMailDeleteFolder(
    account_id: *const c_char,
    folder_id: *const c_char,
    callback: MahoMailReadCallback,
    user_data: *mut c_void,
) -> bool {
    accept_read_call(move || {
        let Ok(account_id) = non_empty(account_id, "account_id") else {
            return false;
        };
        let Ok(folder_id) = non_empty(folder_id, "folder_id") else {
            return false;
        };
        accept_read(callback, user_data, move |ctx| {
            blocking_json(move || {
                let conn = ctx
                    .pool
                    .get()
                    .map_err(|e| MailFfiError::Pool(e.to_string()))?;
                let (folder_path, folder_type): (String, String) = conn
                    .query_row(
                        "SELECT path, folder_type FROM folders WHERE id = ?1 AND account_id = ?2",
                        rusqlite::params![folder_id, account_id],
                        |row| Ok((row.get(0)?, row.get(1)?)),
                    )
                    .map_err(|e| {
                        MailFfiError::Core(ferryx_mail_core::error::AppError::Database(e))
                    })?;

                if folder_type != "custom" {
                    return Err(MailFfiError::Core(
                        ferryx_mail_core::error::AppError::Validation(
                            "Cannot delete system folders".to_string(),
                        ),
                    ));
                }

                drop(conn);
                remote_folder_op(&ctx, &account_id, |client| {
                    client.delete_folder(&folder_path)
                })?;
                let conn = lease(&ctx)?;
                conn.execute(
                    "DELETE FROM folders WHERE id = ?1 AND account_id = ?2",
                    rusqlite::params![folder_id, account_id],
                )?;
                conn.execute(
                    "DELETE FROM folders WHERE (path LIKE ?1 OR path LIKE ?2) AND account_id = ?3",
                    rusqlite::params![
                        format!("{}/%", folder_path),
                        format!("{}.%", folder_path),
                        account_id
                    ],
                )?;
                Ok("{}".to_string())
            })
        })
    })
}

#[no_mangle]
pub extern "C" fn MahoMailGetFolderCounts(
    account_id: *const c_char,
    callback: MahoMailReadCallback,
    user_data: *mut c_void,
) -> bool {
    accept_read_call(move || {
        let Ok(account_id) = non_empty(account_id, "account_id") else {
            return false;
        };
        accept_read(callback, user_data, move |ctx| {
            blocking_json(move || {
                let conn = ctx
                    .pool
                    .get()
                    .map_err(|e| MailFfiError::Pool(e.to_string()))?;
                let counts =
                    ferryx_mail_core::services::folder::get_folder_counts(&conn, &account_id)?;
                Ok(counts)
            })
        })
    })
}

/// Delivers queued mail intents of `account_id` (the sync pass runs this
/// before fetching). Dead-lettered intents are skipped and reported by event.
pub(crate) async fn flush_pending_mail(
    ctx: &crate::state::AppCtx,
    account_id: &str,
) -> Result<usize> {
    mail_replay::flush(ctx, account_id).await
}

#[no_mangle]
pub extern "C" fn MahoMailFlushPendingMutations(
    account_id: *const c_char,
    callback: MahoMailReadCallback,
    user_data: *mut c_void,
) -> bool {
    accept_read_call(move || {
        let Ok(account_id) = non_empty(account_id, "account_id") else {
            return false;
        };
        accept_read(callback, user_data, move |ctx| {
            Box::pin(async move {
                let mail = mail_replay::flush(&ctx, &account_id).await;
                // Attempt both domains even if one is offline; neither can starve the other.
                let calendar =
                    crate::ffi::calendar_api::calendar_replay::flush(&ctx, &account_id).await;
                Ok((mail? + calendar?).to_string())
            })
        })
    })
}

#[no_mangle]
pub extern "C" fn MahoMailGetPendingMutationCount(
    callback: MahoMailReadCallback,
    user_data: *mut c_void,
) -> bool {
    accept_read_call(move || {
        accept_read(callback, user_data, move |ctx| {
            blocking_json(move || {
                let conn = ctx
                    .pool
                    .get()
                    .map_err(|e| MailFfiError::Pool(e.to_string()))?;
                let count =
                    ferryx_mail_core::services::offline_queue::count_pending_mutations(&conn)?;
                Ok(count)
            })
        })
    })
}

#[no_mangle]
pub extern "C" fn MahoMailListPendingMutations(
    account_id: *const c_char,
    callback: MahoMailReadCallback,
    user_data: *mut c_void,
) -> bool {
    accept_read_call(move || {
        let Ok(account_id) = non_empty(account_id, "account_id") else {
            return false;
        };
        accept_read(callback, user_data, move |ctx| {
            blocking_json(move || {
                let conn = ctx
                    .pool
                    .get()
                    .map_err(|e| MailFfiError::Pool(e.to_string()))?;
                let mutations = ferryx_mail_core::services::offline_queue::list_pending_mutations(
                    &conn,
                    &account_id,
                )?;
                Ok(mutations)
            })
        })
    })
}

#[cfg(test)]
mod batch_delivery_tests {
    use super::*;
    use crate::test_support::{ctx, global_ctx_guard, pool_with_seeded_data};
    use std::io::{BufRead, BufReader, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};

    #[derive(Default)]
    struct BatchStats {
        connections: usize,
        capability_commands: usize,
        select_commands: Vec<String>,
        store_commands: Vec<String>,
        move_commands: Vec<String>,
        expunge_commands: Vec<String>,
        search_commands: Vec<String>,
        all_commands: Vec<String>,
        logouts: usize,
    }

    type ReplyFn = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;
    type DropFn = Arc<dyn Fn(&str) -> bool + Send + Sync>;

    struct BatchImapFixture {
        port: u16,
        stats: Arc<Mutex<BatchStats>>,
        shutdown: Arc<AtomicBool>,
        handle: Option<std::thread::JoinHandle<()>>,
    }

    impl BatchImapFixture {
        fn new(custom: Option<ReplyFn>) -> Self {
            Self::new_with_drop(custom, None)
        }

        fn new_with_drop(custom: Option<ReplyFn>, drop_on: Option<DropFn>) -> Self {
            let _ = rustls::crypto::ring::default_provider().install_default();
            let cert = rustls::pki_types::CertificateDer::from(
                include_bytes!("../../../ferryx-mail-core/src/imap_review_fixtures/localhost.der")
                    .to_vec(),
            );
            let key = rustls::pki_types::PrivatePkcs8KeyDer::from(
                include_bytes!(
                    "../../../ferryx-mail-core/src/imap_review_fixtures/localhost-key.der"
                )
                .to_vec(),
            );
            let server_config = Arc::new(
                rustls::ServerConfig::builder()
                    .with_no_client_auth()
                    .with_single_cert(vec![cert.clone()], key.into())
                    .expect("valid TLS fixture config"),
            );
            let mut roots = rustls::RootCertStore::empty();
            roots.add(cert).expect("add localhost cert");
            ferryx_mail_core::imap_client::set_test_root_certs_for_fixture(Some(roots));

            let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback IMAP");
            let port = listener.local_addr().unwrap().port();
            let stats = Arc::new(Mutex::new(BatchStats::default()));
            let stats_clone = Arc::clone(&stats);
            let shutdown = Arc::new(AtomicBool::new(false));
            let shutdown_clone = Arc::clone(&shutdown);

            let handle = std::thread::spawn(move || {
                while !shutdown_clone.load(Ordering::Relaxed) {
                    let Ok((socket, _)) = listener.accept() else {
                        break;
                    };
                    if shutdown_clone.load(Ordering::Relaxed) {
                        break;
                    }
                    stats_clone.lock().unwrap().connections += 1;
                    let Ok(conn) = rustls::ServerConnection::new(Arc::clone(&server_config)) else {
                        continue;
                    };
                    let mut wire = BufReader::new(rustls::StreamOwned::new(conn, socket));
                    if wire
                        .get_mut()
                        .write_all(b"* OK IMAP4rev1 server ready\r\n")
                        .is_err()
                    {
                        continue;
                    }
                    let _ = wire.get_mut().flush();

                    for _ in 0..256 {
                        let mut line = String::new();
                        if wire.read_line(&mut line).unwrap_or(0) == 0 {
                            break;
                        }
                        let trimmed = line.trim_end();
                        if trimmed.is_empty() {
                            continue;
                        }
                        let (tag, command) = trimmed.split_once(' ').unwrap_or((trimmed, ""));
                        let upper = command.to_uppercase();
                        {
                            let mut s = stats_clone.lock().unwrap();
                            s.all_commands.push(command.to_string());
                            if upper.starts_with("SELECT ") {
                                s.select_commands.push(command.to_string());
                            } else if upper.starts_with("CAPABILITY") {
                                s.capability_commands += 1;
                            } else if upper.starts_with("UID STORE ") {
                                s.store_commands.push(command.to_string());
                            } else if upper.starts_with("UID MOVE ") {
                                s.move_commands.push(command.to_string());
                            } else if upper.starts_with("UID EXPUNGE ") {
                                s.expunge_commands.push(command.to_string());
                            } else if upper.starts_with("UID SEARCH ") {
                                s.search_commands.push(command.to_string());
                            } else if upper == "LOGOUT" {
                                s.logouts += 1;
                            }
                        }

                        if let Some(ref should_drop) = drop_on {
                            if should_drop(command) {
                                let _ = wire.get_ref().sock.shutdown(std::net::Shutdown::Both);
                                break;
                            }
                        }

                        let response = if let Some(ref f) = custom {
                            if let Some(reply) = f(command) {
                                format!("{tag} {reply}")
                            } else {
                                default_reply(tag, &upper)
                            }
                        } else {
                            default_reply(tag, &upper)
                        };
                        let _ = wire.get_mut().write_all(response.as_bytes());
                        let _ = wire.get_mut().flush();
                        if upper == "LOGOUT" {
                            break;
                        }
                    }
                }
            });

            Self {
                port,
                stats,
                shutdown,
                handle: Some(handle),
            }
        }
    }

    fn default_reply(tag: &str, upper: &str) -> String {
        if upper.starts_with("SELECT ") {
            format!(
                "* 100 EXISTS\r\n* OK [UIDVALIDITY 1234] epoch\r\n* OK [UIDNEXT 1000] next\r\n{tag} OK [READ-WRITE] complete\r\n"
            )
        } else if upper.starts_with("CAPABILITY") {
            format!("* CAPABILITY IMAP4rev1 MOVE UIDPLUS\r\n{tag} OK complete\r\n")
        } else if upper.starts_with("UID SEARCH ") {
            let uid = if upper.contains("MSG1") {
                501
            } else if upper.contains("MSG2") {
                502
            } else {
                503
            };
            format!("* SEARCH {uid}\r\n{tag} OK complete\r\n")
        } else if upper == "LOGOUT" {
            format!("* BYE done\r\n{tag} OK complete\r\n")
        } else {
            format!("{tag} OK complete\r\n")
        }
    }

    impl Drop for BatchImapFixture {
        fn drop(&mut self) {
            self.shutdown.store(true, Ordering::Relaxed);
            let _ = TcpStream::connect(("127.0.0.1", self.port));
            if let Some(handle) = self.handle.take() {
                let _ = handle.join();
            }
            ferryx_mail_core::imap_client::set_test_root_certs_for_fixture(None);
        }
    }

    fn seed_third_email(ctx: &crate::state::AppCtx) {
        let conn = ctx.pool.get().unwrap();
        conn.execute(
            "INSERT INTO emails (id, account_id, folder_id, uid, message_id, subject, from_address, to_addresses, date, snippet, is_read, is_starred, is_draft, has_attachments, raw_size)
             VALUES ('em3', 'acc1', 'fold1', 3, '<msg3@example.com>', 'Third', 'sender@example.com', '[\"user@example.com\"]', '2024-01-15T12:00:00Z', 'third', 0, 0, 0, 0, 512)",
            [],
        )
        .unwrap();
    }

    #[test]
    fn batch_star_uses_one_imap_session_and_one_bulk_uid_store() {
        let _guard = global_ctx_guard();
        let server = BatchImapFixture::new(None);
        let ctx = ctx(pool_with_seeded_data());
        seed_third_email(&ctx);
        {
            let conn = ctx.pool.get().unwrap();
            conn.execute(
                "UPDATE accounts SET imap_host='localhost', imap_port=?1 WHERE id='acc1'",
                [server.port],
            )
            .unwrap();
            conn.execute("UPDATE folders SET uid_validity=1234", [])
                .unwrap();
            conn.execute("UPDATE emails SET is_starred=0", []).unwrap();
        }

        let ids = vec!["em1".to_string(), "em2".to_string(), "em3".to_string()];
        apply_flag_change(&ctx, &ids, toggle_star_change).expect("batch star succeeds");

        let stats = server.stats.lock().unwrap();
        assert_eq!(
            stats.connections, 1,
            "must reuse one IMAP connection for the whole batch"
        );
        assert_eq!(stats.logouts, 1, "must log out once per account");
        assert_eq!(
            stats.store_commands.len(),
            1,
            "contiguous star mutations must coalesce into one bulk UID STORE: {:?}",
            stats.store_commands
        );
        assert!(
            stats.store_commands[0].contains("1,2,3"),
            "bulk UID STORE must cover all 3 UIDs: {:?}",
            stats.store_commands
        );
        drop(stats);

        let conn = ctx.pool.get().unwrap();
        assert!(
            ferryx_mail_core::services::offline_queue::list_pending_mutations(&conn, "acc1")
                .unwrap()
                .is_empty(),
            "all delivered star mutations must be acknowledged"
        );
    }

    #[test]
    fn batch_move_commits_one_tx_uses_one_imap_session_and_groups_target_selects() {
        let _guard = global_ctx_guard();
        let server = BatchImapFixture::new(None);
        let ctx = ctx(pool_with_seeded_data());
        seed_third_email(&ctx);
        {
            let conn = ctx.pool.get().unwrap();
            conn.execute(
                "UPDATE accounts SET imap_host='localhost', imap_port=?1 WHERE id='acc1'",
                [server.port],
            )
            .unwrap();
            conn.execute("UPDATE folders SET uid_validity=1234", [])
                .unwrap();
        }

        let ids = vec!["em1".to_string(), "em2".to_string(), "em3".to_string()];
        mutate_locations(&ctx, &ids, Relocation::MoveTo("fold2")).expect("batch move succeeds");

        let stats = server.stats.lock().unwrap();
        assert_eq!(
            stats.connections, 1,
            "batch move must open only one IMAP connection"
        );
        assert_eq!(stats.logouts, 1, "batch move must log out once");
        assert_eq!(
            stats.capability_commands, 1,
            "CAPABILITY must be queried at most once per session"
        );
        assert_eq!(
            stats.move_commands.len(),
            1,
            "contiguous same-target moves must coalesce into one bulk UID MOVE: {:?}",
            stats.move_commands
        );
        assert!(
            stats.move_commands[0].contains("1,2,3"),
            "bulk UID MOVE must cover all 3 UIDs: {:?}",
            stats.move_commands
        );
        assert_eq!(
            stats.select_commands.len(),
            2,
            "must select INBOX once and Sent once without ping-ponging: {:?}",
            stats.select_commands
        );
        drop(stats);

        let conn = ctx.pool.get().unwrap();
        assert!(
            ferryx_mail_core::services::offline_queue::list_pending_mutations(&conn, "acc1")
                .unwrap()
                .is_empty(),
            "all moved mutations must be acknowledged"
        );
    }

    #[test]
    fn batch_partial_failure_acknowledges_successes_and_retains_only_failed_item() {
        let _guard = global_ctx_guard();
        let custom: ReplyFn = Arc::new(|command| {
            (command.starts_with("UID STORE 1,2,3 ") || command.starts_with("UID STORE 2 "))
                .then(|| "NO temporary failure\r\n".to_string())
        });
        let server = BatchImapFixture::new(Some(custom));
        let ctx = ctx(pool_with_seeded_data());
        seed_third_email(&ctx);
        {
            let conn = ctx.pool.get().unwrap();
            conn.execute(
                "UPDATE accounts SET imap_host='localhost', imap_port=?1 WHERE id='acc1'",
                [server.port],
            )
            .unwrap();
            conn.execute("UPDATE folders SET uid_validity=1234", [])
                .unwrap();
            conn.execute("UPDATE emails SET is_read=1", []).unwrap();
        }

        let ids = vec!["em1".to_string(), "em2".to_string(), "em3".to_string()];
        apply_flag_change(&ctx, &ids, mark_unread_change).expect("local update succeeds");

        let stats = server.stats.lock().unwrap();
        assert_eq!(
            stats.connections, 1,
            "partial failure batch must still use one IMAP session"
        );
        assert_eq!(stats.logouts, 1);
        drop(stats);

        let conn = ctx.pool.get().unwrap();
        let remaining =
            ferryx_mail_core::services::offline_queue::list_pending_mutations(&conn, "acc1")
                .unwrap();
        assert_eq!(remaining.len(), 1, "only the failed UID must stay queued");
        assert_eq!(remaining[0].email_uid, Some(2));
        assert_eq!(remaining[0].attempts(), 1);
    }

    #[test]
    fn batch_delete_without_trash_rolls_back_atomically() {
        let ctx = ctx(pool_with_seeded_data());
        seed_third_email(&ctx);
        let ids = vec!["em1".to_string(), "em2".to_string(), "em3".to_string()];

        let err = mutate_locations(&ctx, &ids, Relocation::Delete)
            .expect_err("batch delete without Trash must fail");
        assert!(err.to_string().contains(MAIL_NO_TRASH));

        let conn = ctx.pool.get().unwrap();
        let count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM emails WHERE folder_id='fold1'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(count, 3, "no email may be modified when preflight fails");
        assert!(
            ferryx_mail_core::services::offline_queue::list_pending_mutations(&conn, "acc1")
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn fifo_causal_order_executes_inbox_move_before_archive_mutation() {
        let _guard = global_ctx_guard();
        let server = BatchImapFixture::new(None);
        let ctx = ctx(pool_with_seeded_data());
        let batch = {
            let conn = ctx.pool.get().unwrap();
            conn.execute(
                "UPDATE accounts SET imap_host='localhost', imap_port=?1 WHERE id='acc1'",
                [server.port],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO folders (id, account_id, name, path, folder_type, uid_validity)
                 VALUES ('fold-archive', 'acc1', 'Archive', 'Archive', 'archive', 1234)",
                [],
            )
            .unwrap();
            conn.execute("UPDATE folders SET uid_validity=1234", [])
                .unwrap();
            // Simulate local move parking a negative placeholder UID in Archive.
            ferryx_mail_core::services::email::move_email(&conn, "em1", "fold-archive").unwrap();

            // "Archive" sorts lexicographically BEFORE "INBOX"; FIFO causal order must
            // still execute the INBOX -> Archive move BEFORE the Archive star mutation.
            let m_move =
                ferryx_mail_core::services::offline_queue::queue_mutation_with_payload_returning(
                    &conn,
                    "acc1",
                    1,
                    "INBOX",
                    "move",
                    Some("Archive"),
                    Some(&json!({ "message_id": "<msg1@example.com>" })),
                )
                .unwrap();
            let m_star =
                ferryx_mail_core::services::offline_queue::queue_mutation_with_payload_returning(
                    &conn,
                    "acc1",
                    -1,
                    "Archive",
                    "star",
                    None,
                    Some(&json!({ "message_id": "<msg1@example.com>" })),
                )
                .unwrap();
            vec![m_move, m_star]
        };

        let outcomes = mail_replay::deliver_batch(&ctx.pool, &ctx.credential_key, &batch).unwrap();
        assert_eq!(outcomes.len(), 2);
        assert!(matches!(outcomes[0], mail_replay::Outcome::Delivered));
        assert!(matches!(outcomes[1], mail_replay::Outcome::Delivered));

        let stats = server.stats.lock().unwrap();
        let move_pos = stats
            .all_commands
            .iter()
            .position(|c| c.starts_with("UID MOVE 1 "))
            .expect("INBOX move command must run");
        let star_pos = stats
            .all_commands
            .iter()
            .position(|c| c.starts_with("UID STORE 501 "))
            .expect("Archive star must resolve adopted UID 501");
        assert!(
            move_pos < star_pos,
            "INBOX move must execute BEFORE Archive follow-up mutation: {:?}",
            stats.all_commands
        );
        assert_eq!(
            stats.search_commands.len(),
            1,
            "adopted UID must be reused immediately without a second UID SEARCH: {:?}",
            stats.search_commands
        );
        drop(stats);

        let conn = ctx.pool.get().unwrap();
        assert!(
            ferryx_mail_core::services::offline_queue::list_pending_mutations(&conn, "acc1")
                .unwrap()
                .is_empty(),
            "both FIFO mutations must be acknowledged"
        );
        let adopted_uid: i64 = conn
            .query_row("SELECT uid FROM emails WHERE id='em1'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(adopted_uid, 501);
    }

    #[test]
    fn mid_batch_transport_drop_acknowledges_completed_and_leaves_rest_uncounted() {
        let _guard = global_ctx_guard();
        let drop_on: DropFn = Arc::new(|command| command.starts_with("UID STORE 2 "));
        let server = BatchImapFixture::new_with_drop(None, Some(drop_on));
        let ctx = ctx(pool_with_seeded_data());
        seed_third_email(&ctx);
        let batch =
            {
                let conn = ctx.pool.get().unwrap();
                conn.execute(
                    "UPDATE accounts SET imap_host='localhost', imap_port=?1 WHERE id='acc1'",
                    [server.port],
                )
                .unwrap();
                conn.execute("UPDATE folders SET uid_validity=1234", [])
                    .unwrap();

                let m1 =
                ferryx_mail_core::services::offline_queue::queue_mutation_with_payload_returning(
                    &conn, "acc1", 1, "INBOX", "mark_read", None, None,
                )
                .unwrap();
                let m2 =
                ferryx_mail_core::services::offline_queue::queue_mutation_with_payload_returning(
                    &conn, "acc1", 2, "INBOX", "star", None, None,
                )
                .unwrap();
                let m3 =
                ferryx_mail_core::services::offline_queue::queue_mutation_with_payload_returning(
                    &conn, "acc1", 3, "INBOX", "mark_unread", None, None,
                )
                .unwrap();
                vec![m1, m2, m3]
            };

        let outcomes = mail_replay::deliver_batch(&ctx.pool, &ctx.credential_key, &batch).unwrap();
        assert_eq!(outcomes.len(), 3);
        assert!(
            matches!(outcomes[0], mail_replay::Outcome::Delivered),
            "mutation #1 completed before drop must be Delivered: {:?}",
            outcomes[0]
        );
        assert!(
            matches!(outcomes[1], mail_replay::Outcome::Unreachable(_)),
            "dropped mutation #2 must be Unreachable (uncounted): {:?}",
            outcomes[1]
        );
        assert!(
            matches!(outcomes[2], mail_replay::Outcome::Unreachable(_)),
            "unattempted mutation #3 must be Unreachable (uncounted): {:?}",
            outcomes[2]
        );

        let stats = server.stats.lock().unwrap();
        assert!(
            !stats
                .all_commands
                .iter()
                .any(|c| c.starts_with("UID STORE 3 ")),
            "mutation #3 must not be sent onto a dead socket: {:?}",
            stats.all_commands
        );
        drop(stats);

        let conn = ctx.pool.get().unwrap();
        let remaining =
            ferryx_mail_core::services::offline_queue::list_pending_mutations(&conn, "acc1")
                .unwrap();
        assert_eq!(
            remaining.len(),
            2,
            "only mutations #2 and #3 must remain queued"
        );
        assert_eq!(remaining[0].email_uid, Some(2));
        assert_eq!(remaining[0].attempts(), 0);
        assert!(!remaining[0].is_dead_letter());
        assert_eq!(remaining[1].email_uid, Some(3));
        assert_eq!(remaining[1].attempts(), 0);
        assert!(!remaining[1].is_dead_letter());
    }

    #[test]
    fn batch_replay_coalesces_unread_unstar_move_and_permanent_delete_with_single_capability() {
        let _guard = global_ctx_guard();
        let server = BatchImapFixture::new(None);
        let ctx = ctx(pool_with_seeded_data());
        seed_third_email(&ctx);
        let batch = {
            let conn = ctx.pool.get().unwrap();
            conn.execute(
                "INSERT INTO emails (id, account_id, folder_id, uid, message_id, subject, from_address, to_addresses, date, snippet, is_read, is_starred, is_draft, has_attachments, raw_size)
                 VALUES ('em4', 'acc1', 'fold1', 4, '<msg4@example.com>', 'Fourth', 'sender@example.com', '[\"user@example.com\"]', '2024-01-15T13:00:00Z', 'fourth', 0, 0, 0, 0, 512)",
                [],
            )
            .unwrap();
            conn.execute(
                "UPDATE accounts SET imap_host='localhost', imap_port=?1 WHERE id='acc1'",
                [server.port],
            )
            .unwrap();
            conn.execute("UPDATE folders SET uid_validity=1234", [])
                .unwrap();

            let mut rows = Vec::new();
            for uid in [1, 2] {
                rows.push(
                    ferryx_mail_core::services::offline_queue::queue_mutation_with_payload_returning(
                        &conn, "acc1", uid, "INBOX", "mark_unread", None, None,
                    )
                    .unwrap(),
                );
            }
            for uid in [1, 2] {
                rows.push(
                    ferryx_mail_core::services::offline_queue::queue_mutation_with_payload_returning(
                        &conn, "acc1", uid, "INBOX", "unstar", None, None,
                    )
                    .unwrap(),
                );
            }
            for uid in [1, 2] {
                rows.push(
                    ferryx_mail_core::services::offline_queue::queue_mutation_with_payload_returning(
                        &conn, "acc1", uid, "INBOX", "move", Some("Sent"), None,
                    )
                    .unwrap(),
                );
            }
            for uid in [3, 4] {
                rows.push(
                    ferryx_mail_core::services::offline_queue::queue_mutation_with_payload_returning(
                        &conn, "acc1", uid, "INBOX", "delete", None, None,
                    )
                    .unwrap(),
                );
            }
            rows
        };

        let outcomes = mail_replay::deliver_batch(&ctx.pool, &ctx.credential_key, &batch).unwrap();
        assert_eq!(outcomes.len(), 8);
        assert!(outcomes
            .iter()
            .all(|o| matches!(o, mail_replay::Outcome::Delivered)));

        let stats = server.stats.lock().unwrap();
        assert_eq!(stats.connections, 1);
        assert_eq!(
            stats.capability_commands, 1,
            "CAPABILITY must be queried at most once across move and delete bulk commands"
        );
        assert_eq!(
            stats.store_commands,
            vec![
                "UID STORE 1,2 -FLAGS.SILENT (\\Seen)".to_string(),
                "UID STORE 1,2 -FLAGS.SILENT (\\Flagged)".to_string(),
                "UID STORE 3,4 +FLAGS.SILENT (\\Deleted)".to_string(),
            ]
        );
        assert_eq!(stats.move_commands.len(), 1);
        assert!(
            stats.move_commands[0].starts_with("UID MOVE 1,2 "),
            "{:?}",
            stats.move_commands
        );
        assert_eq!(stats.expunge_commands, vec!["UID EXPUNGE 3,4".to_string()]);
        drop(stats);

        let conn = ctx.pool.get().unwrap();
        assert!(
            ferryx_mail_core::services::offline_queue::list_pending_mutations(&conn, "acc1")
                .unwrap()
                .is_empty()
        );
    }
}
