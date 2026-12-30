use rusqlite::{params, Connection, OptionalExtension as _};
use serde::Serialize;
use uuid::Uuid;

use crate::error::AppError;
use crate::mailbox::{MailProtocol, MailboxOperation};

#[derive(Debug, Clone, Serialize)]
pub struct PendingMutation {
    pub id: String,
    pub account_id: String,
    pub email_uid: Option<i64>,
    pub folder_path: Option<String>,
    pub mutation_type: String,
    pub target_folder: Option<String>,
    pub created_at: String,
    pub calendar_event_id: Option<String>,
    pub payload_json: Option<String>,
}

pub fn queue_mutation(
    conn: &Connection,
    account_id: &str,
    email_uid: i64,
    folder_path: &str,
    mutation_type: &str,
    target_folder: Option<&str>,
) -> Result<(), AppError> {
    queue_mutation_with_payload(
        conn,
        account_id,
        email_uid,
        folder_path,
        mutation_type,
        target_folder,
        None,
    )
}

fn insert_mail_mutation(
    conn: &Connection,
    account_id: &str,
    email_uid: i64,
    folder_path: &str,
    mutation_type: &str,
    target_folder: Option<&str>,
    extra_payload: Option<&serde_json::Value>,
) -> Result<String, AppError> {
    refuse_unsupported(conn, account_id, mutation_type)?;
    let id = Uuid::new_v4().to_string();
    let epoch: i64 = conn.query_row(
        "SELECT COALESCE((SELECT uid_validity FROM folders WHERE account_id=?1 AND path=?2), 0)",
        params![account_id, folder_path],
        |row| row.get(0),
    )?;
    let mut payload = serde_json::json!({"uid_validity": epoch});
    // Delivery addresses the server copy by this when the UID alone cannot.
    if let Some(remote_id) =
        crate::mailbox::store::remote_id_for(conn, account_id, folder_path, email_uid)?
    {
        payload["remote_id"] = remote_id.into();
    }
    if let (Some(extra), Some(fields)) = (
        extra_payload.and_then(|value| value.as_object()),
        payload.as_object_mut(),
    ) {
        for (key, value) in extra {
            fields.insert(key.clone(), value.clone());
        }
    }
    conn.execute(
        "INSERT OR REPLACE INTO pending_mutations (id, account_id, email_uid, folder_path, mutation_type, target_folder, payload_json)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![id, account_id, email_uid, folder_path, mutation_type, target_folder, payload.to_string()],
    )?;
    Ok(id)
}

/// An operation the account's backend cannot deliver is never queued.
fn refuse_unsupported(
    conn: &Connection,
    account_id: &str,
    mutation_type: &str,
) -> Result<(), AppError> {
    let protocol: Option<String> = conn
        .query_row(
            "SELECT protocol FROM accounts WHERE id = ?1",
            [account_id],
            |row| row.get(0),
        )
        .optional()?;
    let Some(protocol) = protocol else {
        return Ok(());
    };
    let protocol = MailProtocol::parse(&protocol);
    // POP3 changes are local by design; delivery completes them without a server call.
    if protocol == MailProtocol::Pop3 {
        return Ok(());
    }
    let capabilities = protocol.capabilities();
    let (operation, supported) = match mutation_type {
        "mark_read" | "mark_unread" | "star" | "unstar" => {
            (MailboxOperation::Flags, capabilities.flags)
        }
        "move" => (MailboxOperation::Move, capabilities.move_messages),
        "delete" | "permanent_delete" => (MailboxOperation::Delete, capabilities.delete),
        _ => return Ok(()),
    };
    if supported {
        Ok(())
    } else {
        Err(AppError::Unsupported(operation))
    }
}

/// `queue_mutation` plus extra payload fields the delivery step needs when the
/// local row cannot name its server copy by UID. A folder move parks a negative
/// placeholder UID on the row until the next sync learns the real one, so the
/// intent carries the Message-ID it can be resolved by in the meantime.
pub fn queue_mutation_with_payload(
    conn: &Connection,
    account_id: &str,
    email_uid: i64,
    folder_path: &str,
    mutation_type: &str,
    target_folder: Option<&str>,
    extra_payload: Option<&serde_json::Value>,
) -> Result<(), AppError> {
    let _ = insert_mail_mutation(
        conn,
        account_id,
        email_uid,
        folder_path,
        mutation_type,
        target_folder,
        extra_payload,
    )?;
    Ok(())
}

/// Inserts or replaces a mail mutation and fetches the persisted row by primary
/// key (`O(1)` instead of scanning `pending_mutations` for the account).
pub fn queue_mutation_with_payload_returning(
    conn: &Connection,
    account_id: &str,
    email_uid: i64,
    folder_path: &str,
    mutation_type: &str,
    target_folder: Option<&str>,
    extra_payload: Option<&serde_json::Value>,
) -> Result<PendingMutation, AppError> {
    let id = insert_mail_mutation(
        conn,
        account_id,
        email_uid,
        folder_path,
        mutation_type,
        target_folder,
        extra_payload,
    )?;
    get_pending_mutation_by_id(conn, &id)?
        .ok_or_else(|| AppError::Internal("queued mutation missing".into()))
}

/// Pending remote intent takes precedence over a fetched provider snapshot.
///
/// A dead-lettered intent is not pending: it will never be delivered, so it
/// must not hide the server's view of that UID from sync forever.
pub fn has_pending_mail_mutation(
    conn: &Connection,
    account: &str,
    folder: &str,
    uid: u32,
) -> Result<bool, AppError> {
    Ok(conn.query_row(
        &format!(
            "SELECT EXISTS(SELECT 1 FROM pending_mutations WHERE account_id=?1 AND folder_path=?2 AND email_uid=?3
               AND calendar_event_id IS NULL AND {LIVE_MUTATION})"
        ),
        params![account, folder, uid], |row| row.get(0),
    )?)
}

/// All UIDs in `(account, folder)` with a live (non-dead-letter) pending mail
/// mutation. Preloading this set once per folder sync avoids N+1 JSON-parsing
/// scans under the global `DbPool` mutex while preserving exact parity with
/// [`has_pending_mail_mutation`].
pub fn pending_mail_mutation_uids(
    conn: &Connection,
    account: &str,
    folder: &str,
) -> Result<std::collections::HashSet<u32>, AppError> {
    let mut stmt = conn.prepare(&format!(
        "SELECT DISTINCT email_uid FROM pending_mutations
         WHERE account_id = ?1 AND folder_path = ?2 AND email_uid IS NOT NULL
           AND calendar_event_id IS NULL AND {LIVE_MUTATION}"
    ))?;
    let rows = stmt.query_map(params![account, folder], |row| row.get::<_, i64>(0))?;
    let mut uids = std::collections::HashSet::new();
    for row in rows {
        if let Ok(uid) = u32::try_from(row?) {
            uids.insert(uid);
        }
    }
    Ok(uids)
}

/// Whether an undelivered mail intent still names `folder` as its source or
/// target. Sync must not delete such a folder's local copy (B8).
pub fn has_live_mail_mutation_for_folder(
    conn: &Connection,
    account: &str,
    folder: &str,
) -> Result<bool, AppError> {
    Ok(conn.query_row(
        &format!(
            "SELECT EXISTS(SELECT 1 FROM pending_mutations WHERE account_id=?1
               AND (folder_path=?2 OR target_folder=?2) AND calendar_event_id IS NULL AND {LIVE_MUTATION})"
        ),
        params![account, folder], |row| row.get(0),
    )?)
}

/// Delivery attempts that reached the server before a mail mutation is
/// dead-lettered. Connection and credential failures are not counted: being
/// offline for a week must not discard the user's intent.
pub const MAX_MUTATION_ATTEMPTS: u32 = 5;

/// Dead letters are kept this long for inspection, then pruned.
pub const DEAD_LETTER_RETENTION_DAYS: u32 = 30;

/// SQL predicate selecting rows that are still meant to be delivered. The
/// `CASE` keeps `json_extract` away from a payload that is not JSON.
const LIVE_MUTATION: &str = "(CASE WHEN payload_json IS NOT NULL AND json_valid(payload_json)
    THEN COALESCE(json_extract(payload_json, '$.dead_letter'), 0) ELSE 0 END) = 0";

/// What a failed delivery did to the queued row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MutationFailure {
    /// Kept for another attempt; carries the attempt count so far.
    Retained(u32),
    /// Will never be delivered; kept for inspection, ignored by sync and flush.
    DeadLettered,
}

impl PendingMutation {
    fn payload(&self) -> serde_json::Map<String, serde_json::Value> {
        self.payload_json
            .as_deref()
            .and_then(|raw| serde_json::from_str::<serde_json::Value>(raw).ok())
            .and_then(|value| value.as_object().cloned())
            .unwrap_or_default()
    }

    /// Whether the row was dead-lettered.
    pub fn is_dead_letter(&self) -> bool {
        self.payload()
            .get("dead_letter")
            .and_then(|value| value.as_bool())
            .unwrap_or(false)
    }

    /// Delivery attempts recorded so far.
    pub fn attempts(&self) -> u32 {
        self.payload()
            .get("attempts")
            .and_then(|value| value.as_u64())
            .and_then(|value| u32::try_from(value).ok())
            .unwrap_or(0)
    }
}

/// Mail intents still to be delivered for `account_id`, oldest first; calendar
/// rows and dead letters are excluded.
pub fn list_deliverable_mail_mutations(
    conn: &Connection,
    account_id: &str,
) -> Result<Vec<PendingMutation>, AppError> {
    Ok(list_pending_mutations(conn, account_id)?
        .into_iter()
        .filter(|row| {
            row.calendar_event_id.is_none() && !row.mutation_type.starts_with("calendar_")
        })
        .filter(|row| !row.is_dead_letter())
        .collect())
}

/// Records one failed delivery of `id`. A `permanent` failure, or the
/// [`MAX_MUTATION_ATTEMPTS`]th counted one, dead-letters the row; otherwise the
/// attempt count is bumped and the row stays queued.
pub fn record_mutation_failure(
    conn: &Connection,
    id: &str,
    error: &str,
    permanent: bool,
) -> Result<MutationFailure, AppError> {
    let payload: Option<Option<String>> = conn
        .query_row(
            "SELECT payload_json FROM pending_mutations WHERE id = ?1",
            params![id],
            |row| row.get(0),
        )
        .map(Some)
        .or_else(|err| match err {
            rusqlite::Error::QueryReturnedNoRows => Ok(None),
            other => Err(other),
        })?;
    let Some(payload) = payload else {
        // Already acknowledged or replaced by a newer intent.
        return Ok(MutationFailure::DeadLettered);
    };
    let mut fields = payload
        .as_deref()
        .and_then(|raw| serde_json::from_str::<serde_json::Value>(raw).ok())
        .and_then(|value| value.as_object().cloned())
        .unwrap_or_default();
    let attempts = fields
        .get("attempts")
        .and_then(|value| value.as_u64())
        .and_then(|value| u32::try_from(value).ok())
        .unwrap_or(0)
        .saturating_add(1);
    let dead = permanent || attempts >= MAX_MUTATION_ATTEMPTS;
    fields.insert("attempts".into(), attempts.into());
    fields.insert(
        "last_error".into(),
        error.chars().take(500).collect::<String>().into(),
    );
    if dead {
        fields.insert("dead_letter".into(), true.into());
        fields.insert("dead_at".into(), chrono::Utc::now().to_rfc3339().into());
    }
    conn.execute(
        "UPDATE pending_mutations SET payload_json = ?1 WHERE id = ?2",
        params![serde_json::Value::Object(fields).to_string(), id],
    )?;
    Ok(if dead {
        MutationFailure::DeadLettered
    } else {
        MutationFailure::Retained(attempts)
    })
}

/// Removes dead letters older than [`DEAD_LETTER_RETENTION_DAYS`].
pub fn prune_dead_letters(conn: &Connection, account_id: &str) -> Result<usize, AppError> {
    let cutoff = (chrono::Utc::now()
        - chrono::Duration::days(i64::from(DEAD_LETTER_RETENTION_DAYS)))
    .to_rfc3339();
    let mut removed = 0;
    for row in list_pending_mutations(conn, account_id)? {
        if !row.is_dead_letter() {
            continue;
        }
        let dead_at = row
            .payload()
            .get("dead_at")
            .and_then(|value| value.as_str())
            .map(str::to_string);
        if dead_at.as_deref().is_some_and(|at| at < cutoff.as_str()) {
            remove_mutation(conn, &row.id)?;
            removed += 1;
        }
    }
    Ok(removed)
}

pub fn queue_calendar_mutation(
    conn: &Connection,
    account_id: &str,
    mutation_type: &str,
    event_id: &str,
    payload_json: Option<&str>,
) -> Result<(), AppError> {
    if mutation_type == "calendar_update" {
        let existing_create: Option<(String, Option<String>)> = conn.query_row(
            "SELECT id, payload_json FROM pending_mutations 
             WHERE account_id = ?1 AND calendar_event_id = ?2 AND mutation_type = 'calendar_create'",
            params![account_id, event_id],
            |row| Ok((row.get(0)?, row.get::<_, Option<String>>(1)?)),
        ).ok();

        if let Some((row_id, create_payload_opt)) = existing_create {
            if let Some(update_payload_str) = payload_json {
                if let Ok(mut create_val) = serde_json::from_str::<serde_json::Value>(
                    create_payload_opt.as_deref().unwrap_or("{}"),
                ) {
                    if let Ok(update_val) =
                        serde_json::from_str::<serde_json::Value>(update_payload_str)
                    {
                        if let (Some(c_obj), Some(u_obj)) =
                            (create_val.as_object_mut(), update_val.as_object())
                        {
                            for (k, v) in u_obj {
                                c_obj.insert(k.clone(), v.clone());
                            }
                            let merged_payload =
                                serde_json::to_string(&create_val).unwrap_or_default();
                            conn.execute(
                                "UPDATE pending_mutations SET payload_json = ?1 WHERE id = ?2",
                                params![merged_payload, row_id],
                            )?;
                            return Ok(());
                        }
                    }
                }
            }
        }

        let existing_update: Option<(String, Option<String>)> = conn.query_row(
            "SELECT id, payload_json FROM pending_mutations 
             WHERE account_id = ?1 AND calendar_event_id = ?2 AND mutation_type = 'calendar_update'",
            params![account_id, event_id],
            |row| Ok((row.get(0)?, row.get::<_, Option<String>>(1)?)),
        ).ok();

        if let Some((row_id, update_payload_opt)) = existing_update {
            if let Some(update_payload_str) = payload_json {
                if let Ok(mut existing_val) = serde_json::from_str::<serde_json::Value>(
                    update_payload_opt.as_deref().unwrap_or("{}"),
                ) {
                    if let Ok(update_val) =
                        serde_json::from_str::<serde_json::Value>(update_payload_str)
                    {
                        if let (Some(e_obj), Some(u_obj)) =
                            (existing_val.as_object_mut(), update_val.as_object())
                        {
                            for (k, v) in u_obj {
                                e_obj.insert(k.clone(), v.clone());
                            }
                            let merged_payload =
                                serde_json::to_string(&existing_val).unwrap_or_default();
                            conn.execute(
                                "UPDATE pending_mutations SET payload_json = ?1 WHERE id = ?2",
                                params![merged_payload, row_id],
                            )?;
                            return Ok(());
                        }
                    }
                }
            }
        }
    }

    if mutation_type == "calendar_delete" {
        let existing_create: Option<String> = conn.query_row(
            "SELECT id FROM pending_mutations 
             WHERE account_id = ?1 AND calendar_event_id = ?2 AND mutation_type = 'calendar_create'",
            params![account_id, event_id],
            |row| row.get(0),
        ).ok();

        if existing_create.is_some() {
            conn.execute(
                "DELETE FROM pending_mutations WHERE account_id = ?1 AND calendar_event_id = ?2",
                params![account_id, event_id],
            )?;
            return Ok(());
        }
    }

    conn.execute(
        "DELETE FROM pending_mutations
         WHERE account_id = ?1 AND calendar_event_id = ?2 AND mutation_type = ?3",
        params![account_id, event_id, mutation_type],
    )?;

    let id = Uuid::new_v4().to_string();
    conn.execute(
        "INSERT INTO pending_mutations
            (id, account_id, email_uid, folder_path, mutation_type, target_folder,
             calendar_event_id, payload_json)
         VALUES (?1, ?2, NULL, NULL, ?3, NULL, ?4, ?5)",
        params![id, account_id, mutation_type, event_id, payload_json],
    )?;
    Ok(())
}

fn map_pending_mutation_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<PendingMutation> {
    Ok(PendingMutation {
        id: row.get(0)?,
        account_id: row.get(1)?,
        email_uid: row.get(2).ok(),
        folder_path: row.get(3).ok(),
        mutation_type: row.get(4)?,
        target_folder: row.get(5).ok().flatten(),
        created_at: row.get(6)?,
        calendar_event_id: row.get(7).ok().flatten(),
        payload_json: row.get(8).ok().flatten(),
    })
}

/// Single-row primary-key lookup into `pending_mutations` (`O(1)`).
pub fn get_pending_mutation_by_id(
    conn: &Connection,
    id: &str,
) -> Result<Option<PendingMutation>, AppError> {
    let row = conn
        .query_row(
            "SELECT id, account_id, email_uid, folder_path, mutation_type, target_folder, created_at,
                    calendar_event_id, payload_json
             FROM pending_mutations WHERE id = ?1",
            params![id],
            map_pending_mutation_row,
        )
        .map(Some)
        .or_else(|err| match err {
            rusqlite::Error::QueryReturnedNoRows => Ok(None),
            other => Err(other),
        })?;
    Ok(row)
}

pub fn list_pending_mutations(
    conn: &Connection,
    account_id: &str,
) -> Result<Vec<PendingMutation>, AppError> {
    let mut stmt = conn.prepare(
        "SELECT id, account_id, email_uid, folder_path, mutation_type, target_folder, created_at,
                calendar_event_id, payload_json
         FROM pending_mutations WHERE account_id = ?1 ORDER BY created_at ASC, rowid ASC",
    )?;
    let rows = stmt
        .query_map(params![account_id], map_pending_mutation_row)?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

pub fn remove_mutation(conn: &Connection, id: &str) -> Result<(), AppError> {
    conn.execute("DELETE FROM pending_mutations WHERE id = ?1", params![id])?;
    Ok(())
}

pub fn clear_mutations(conn: &Connection, account_id: &str) -> Result<(), AppError> {
    conn.execute(
        "DELETE FROM pending_mutations WHERE account_id = ?1",
        params![account_id],
    )?;
    Ok(())
}

/// Intents still to be delivered; dead letters are not counted.
pub fn count_pending_mutations(conn: &Connection) -> Result<i64, AppError> {
    let count: i64 = conn.query_row(
        &format!("SELECT COUNT(*) FROM pending_mutations WHERE {LIVE_MUTATION}"),
        [],
        |row| row.get(0),
    )?;
    Ok(count)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_helpers::setup_test_db;

    fn seed_account(conn: &Connection) {
        conn.execute(
            "INSERT INTO accounts (id, email, display_name, imap_host, imap_port, imap_encryption, smtp_host, smtp_port, smtp_encryption, username)
             VALUES ('acc1', 'test@test.com', 'Test', 'imap.test.com', 993, 'Tls', 'smtp.test.com', 587, 'Tls', 'test@test.com')",
            [],
        ).unwrap();
    }

    #[test]
    fn test_queue_and_list_mutations() {
        let conn = setup_test_db();
        seed_account(&conn);

        queue_mutation(&conn, "acc1", 100, "INBOX", "mark_read", None).unwrap();
        queue_mutation(&conn, "acc1", 101, "INBOX", "star", None).unwrap();

        let mutations = list_pending_mutations(&conn, "acc1").unwrap();
        assert_eq!(mutations.len(), 2);
        assert_eq!(mutations[0].email_uid, Some(100));
        assert_eq!(mutations[0].mutation_type, "mark_read");
        assert_eq!(mutations[1].mutation_type, "star");
    }

    #[test]
    fn an_unsupported_operation_is_refused_without_queuing() {
        let conn = setup_test_db();
        seed_account(&conn);
        conn.execute(
            "UPDATE accounts SET protocol = 'from-a-newer-build' WHERE id = 'acc1'",
            [],
        )
        .unwrap();

        let refused = queue_mutation(&conn, "acc1", 100, "INBOX", "star", None);

        assert!(matches!(
            refused,
            Err(AppError::Unsupported(MailboxOperation::Flags))
        ));
        assert_eq!(count_pending_mutations(&conn).unwrap(), 0);
    }

    #[test]
    fn test_queue_mutation_deduplicates() {
        let conn = setup_test_db();
        seed_account(&conn);

        queue_mutation(&conn, "acc1", 100, "INBOX", "star", None).unwrap();
        queue_mutation(&conn, "acc1", 100, "INBOX", "star", None).unwrap();
        queue_mutation(&conn, "acc1", 100, "INBOX", "star", None).unwrap();

        let mutations = list_pending_mutations(&conn, "acc1").unwrap();
        assert_eq!(mutations.len(), 1);
    }

    #[test]
    fn test_remove_mutation() {
        let conn = setup_test_db();
        seed_account(&conn);

        queue_mutation(&conn, "acc1", 100, "INBOX", "mark_read", None).unwrap();
        let mutations = list_pending_mutations(&conn, "acc1").unwrap();
        assert_eq!(mutations.len(), 1);

        remove_mutation(&conn, &mutations[0].id).unwrap();
        let after = list_pending_mutations(&conn, "acc1").unwrap();
        assert_eq!(after.len(), 0);
    }

    #[test]
    fn test_clear_mutations() {
        let conn = setup_test_db();
        seed_account(&conn);

        queue_mutation(&conn, "acc1", 100, "INBOX", "mark_read", None).unwrap();
        queue_mutation(&conn, "acc1", 101, "INBOX", "star", None).unwrap();

        clear_mutations(&conn, "acc1").unwrap();
        let mutations = list_pending_mutations(&conn, "acc1").unwrap();
        assert_eq!(mutations.len(), 0);
    }

    #[test]
    fn test_count_pending_mutations() {
        let conn = setup_test_db();
        seed_account(&conn);

        assert_eq!(count_pending_mutations(&conn).unwrap(), 0);

        queue_mutation(&conn, "acc1", 100, "INBOX", "mark_read", None).unwrap();
        queue_mutation(&conn, "acc1", 101, "INBOX", "star", None).unwrap();

        assert_eq!(count_pending_mutations(&conn).unwrap(), 2);
    }

    #[test]
    fn dead_letter_after_max_counted_attempts_unhides_uid() {
        let conn = setup_test_db();
        seed_account(&conn);
        queue_mutation(&conn, "acc1", 100, "INBOX", "star", None).unwrap();
        let id = list_pending_mutations(&conn, "acc1").unwrap()[0].id.clone();
        for attempt in 1..MAX_MUTATION_ATTEMPTS {
            assert_eq!(
                record_mutation_failure(&conn, &id, "NO store refused", false).unwrap(),
                MutationFailure::Retained(attempt)
            );
            assert!(has_pending_mail_mutation(&conn, "acc1", "INBOX", 100).unwrap());
        }
        assert_eq!(
            record_mutation_failure(&conn, &id, "NO store refused", false).unwrap(),
            MutationFailure::DeadLettered
        );
        assert!(
            !has_pending_mail_mutation(&conn, "acc1", "INBOX", 100).unwrap(),
            "a dead letter must not hide the UID from sync"
        );
        assert!(list_deliverable_mail_mutations(&conn, "acc1")
            .unwrap()
            .is_empty());
        assert_eq!(count_pending_mutations(&conn).unwrap(), 0);
        let rows = list_pending_mutations(&conn, "acc1").unwrap();
        assert_eq!(rows.len(), 1, "dead letters are kept for inspection");
        assert!(rows[0].is_dead_letter());
        assert_eq!(rows[0].attempts(), MAX_MUTATION_ATTEMPTS);
    }

    #[test]
    fn permanent_failure_dead_letters_immediately_and_requeue_revives() {
        let conn = setup_test_db();
        seed_account(&conn);
        queue_mutation(&conn, "acc1", 7, "INBOX", "delete", None).unwrap();
        let id = list_pending_mutations(&conn, "acc1").unwrap()[0].id.clone();
        assert_eq!(
            record_mutation_failure(&conn, &id, "no UIDPLUS", true).unwrap(),
            MutationFailure::DeadLettered
        );
        assert!(!has_pending_mail_mutation(&conn, "acc1", "INBOX", 7).unwrap());
        // A fresh intent for the same message replaces the dead letter.
        queue_mutation(&conn, "acc1", 7, "INBOX", "delete", None).unwrap();
        let deliverable = list_deliverable_mail_mutations(&conn, "acc1").unwrap();
        assert_eq!(deliverable.len(), 1);
        assert_eq!(deliverable[0].attempts(), 0);
        assert!(has_pending_mail_mutation(&conn, "acc1", "INBOX", 7).unwrap());
    }

    #[test]
    fn prune_removes_only_old_dead_letters() {
        let conn = setup_test_db();
        seed_account(&conn);
        queue_mutation(&conn, "acc1", 1, "INBOX", "star", None).unwrap();
        queue_mutation(&conn, "acc1", 2, "INBOX", "star", None).unwrap();
        queue_mutation(&conn, "acc1", 3, "INBOX", "star", None).unwrap();
        let rows = list_pending_mutations(&conn, "acc1").unwrap();
        record_mutation_failure(&conn, &rows[0].id, "gone", true).unwrap();
        record_mutation_failure(&conn, &rows[1].id, "gone", true).unwrap();
        conn.execute(
            "UPDATE pending_mutations SET payload_json = json_set(payload_json, '$.dead_at', '2000-01-01T00:00:00+00:00') WHERE id = ?1",
            params![rows[0].id],
        )
        .unwrap();
        assert_eq!(prune_dead_letters(&conn, "acc1").unwrap(), 1);
        assert_eq!(list_pending_mutations(&conn, "acc1").unwrap().len(), 2);
    }

    #[test]
    fn test_queue_mutation_with_target_folder() {
        let conn = setup_test_db();
        seed_account(&conn);

        queue_mutation(&conn, "acc1", 100, "INBOX", "move", Some("Archive")).unwrap();
        let mutations = list_pending_mutations(&conn, "acc1").unwrap();
        assert_eq!(mutations.len(), 1);
        assert_eq!(mutations[0].target_folder.as_deref(), Some("Archive"));
    }

    #[test]
    fn test_queue_mutation_with_payload_returning_and_get_by_id() {
        let conn = setup_test_db();
        seed_account(&conn);
        conn.execute(
            "INSERT INTO folders (id, account_id, name, path, folder_type, uid_validity)
             VALUES ('fold1', 'acc1', 'INBOX', 'INBOX', 'inbox', 777)",
            [],
        )
        .unwrap();

        assert!(get_pending_mutation_by_id(&conn, "nonexistent")
            .unwrap()
            .is_none());

        let first = queue_mutation_with_payload_returning(
            &conn,
            "acc1",
            42,
            "INBOX",
            "move",
            Some("Archive"),
            Some(&serde_json::json!({ "message_id": "<m1@example.com>" })),
        )
        .unwrap();
        assert_eq!(first.account_id, "acc1");
        assert_eq!(first.email_uid, Some(42));
        assert_eq!(first.folder_path.as_deref(), Some("INBOX"));
        assert_eq!(first.mutation_type, "move");
        assert_eq!(first.target_folder.as_deref(), Some("Archive"));
        let first_payload: serde_json::Value =
            serde_json::from_str(first.payload_json.as_deref().unwrap()).unwrap();
        assert_eq!(first_payload["uid_validity"], 777);
        assert_eq!(first_payload["message_id"], "<m1@example.com>");

        let fetched = get_pending_mutation_by_id(&conn, &first.id)
            .unwrap()
            .expect("inserted row must be retrievable by primary key");
        assert_eq!(fetched.id, first.id);
        assert_eq!(fetched.payload_json, first.payload_json);

        // Upserting the same identity replaces the row with a new primary key.
        let replaced = queue_mutation_with_payload_returning(
            &conn,
            "acc1",
            42,
            "INBOX",
            "move",
            Some("Trash"),
            Some(&serde_json::json!({ "message_id": "<m2@example.com>" })),
        )
        .unwrap();
        assert_ne!(replaced.id, first.id);
        assert_eq!(replaced.target_folder.as_deref(), Some("Trash"));
        assert!(get_pending_mutation_by_id(&conn, &first.id)
            .unwrap()
            .is_none());
        let fetched_replaced = get_pending_mutation_by_id(&conn, &replaced.id)
            .unwrap()
            .expect("replaced row must be retrievable by its new primary key");
        assert_eq!(fetched_replaced.target_folder.as_deref(), Some("Trash"));
    }

    #[test]
    fn pending_mail_mutation_uids_matches_per_uid_predicate_for_dead_letter_and_malformed_json() {
        let conn = setup_test_db();
        seed_account(&conn);

        // Live mutation (UID 10)
        queue_mutation(&conn, "acc1", 10, "INBOX", "mark_read", None).unwrap();
        // Multiple live mutations on the same UID (UID 11)
        queue_mutation(&conn, "acc1", 11, "INBOX", "mark_read", None).unwrap();
        queue_mutation(&conn, "acc1", 11, "INBOX", "star", None).unwrap();
        // Dead-lettered mutation (UID 12) -> must NOT be returned
        queue_mutation(&conn, "acc1", 12, "INBOX", "delete", None).unwrap();
        let dead_id: String = conn
            .query_row(
                "SELECT id FROM pending_mutations WHERE account_id = 'acc1' AND email_uid = 12",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            record_mutation_failure(&conn, &dead_id, "permanent", true).unwrap(),
            MutationFailure::DeadLettered
        );
        // Malformed JSON payload (UID 13) -> treated as live by LIVE_MUTATION
        conn.execute(
            "INSERT INTO pending_mutations (id, account_id, email_uid, folder_path, mutation_type, payload_json)
             VALUES ('malformed-13', 'acc1', 13, 'INBOX', 'star', '{not-valid-json')",
            [],
        )
        .unwrap();
        // NULL payload (UID 14) -> treated as live by LIVE_MUTATION
        conn.execute(
            "INSERT INTO pending_mutations (id, account_id, email_uid, folder_path, mutation_type, payload_json)
             VALUES ('null-14', 'acc1', 14, 'INBOX', 'star', NULL)",
            [],
        )
        .unwrap();
        // Negative placeholder UID -> skipped cleanly
        conn.execute(
            "INSERT INTO pending_mutations (id, account_id, email_uid, folder_path, mutation_type, payload_json)
             VALUES ('neg-1', 'acc1', -5, 'INBOX', 'move', '{\"uid_validity\":1}')",
            [],
        )
        .unwrap();
        // Different folder (UID 15) & calendar mutation (UID 16) -> excluded
        queue_mutation(&conn, "acc1", 15, "Archive", "mark_read", None).unwrap();
        conn.execute(
            "INSERT INTO pending_mutations (id, account_id, email_uid, folder_path, mutation_type, calendar_event_id, payload_json)
             VALUES ('cal-16', 'acc1', 16, 'INBOX', 'calendar_update', 'evt-1', '{}')",
            [],
        )
        .unwrap();

        let set = pending_mail_mutation_uids(&conn, "acc1", "INBOX").unwrap();
        let expected: std::collections::HashSet<u32> = [10, 11, 13, 14].into_iter().collect();
        assert_eq!(set, expected);

        // Verify 1-to-1 parity with has_pending_mail_mutation for every tested UID.
        for uid in 10..=16_u32 {
            assert_eq!(
                set.contains(&uid),
                has_pending_mail_mutation(&conn, "acc1", "INBOX", uid).unwrap(),
                "parity mismatch for uid={uid}"
            );
        }
    }
}
