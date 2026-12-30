// Copyright 2026 Maho Browser. All rights reserved.

use rusqlite::params;
use serde::{Deserialize, Serialize};
use std::ffi::{c_void, CStr};
use std::os::raw::c_char;
use uuid::Uuid;

use crate::error::{MailFfiError, Result};
use crate::ffi::read_api::{accept_read, accept_read_call, blocking_json, MahoMailReadCallback};
use ferryx_mail_core::models::email::EmailSummary;

fn c_string(ptr: *const c_char, name: &'static str) -> Result<String> {
    if ptr.is_null() {
        return Err(MailFfiError::InvalidArg(name));
    }
    // SAFETY: ptr is non-null and is guaranteed by caller to be a valid NUL-terminated string
    let value = unsafe { CStr::from_ptr(ptr) };
    value
        .to_str()
        .map(str::to_owned)
        .map_err(|_| MailFfiError::InvalidArg(name))
}

fn non_empty(ptr: *const c_char, name: &'static str) -> Result<String> {
    let value = c_string(ptr, name)?;
    if value.trim().is_empty() {
        return Err(MailFfiError::InvalidArg(name));
    }
    Ok(value)
}

fn opt_c_string(ptr: *const c_char, name: &'static str) -> Result<Option<String>> {
    if ptr.is_null() {
        return Ok(None);
    }
    let s = c_string(ptr, name)?;
    if s.trim().is_empty() {
        Ok(None)
    } else {
        Ok(Some(s))
    }
}

fn map_email_summary(row: &rusqlite::Row) -> rusqlite::Result<EmailSummary> {
    Ok(EmailSummary {
        id: row.get("id")?,
        account_id: row.get("account_id")?,
        folder_id: row.get("folder_id")?,
        uid: row.get("uid")?,
        message_id: row.get("message_id")?,
        subject: row.get("subject")?,
        from_address: row.get("from_address")?,
        from_name: row.get("from_name")?,
        date: row.get("date")?,
        snippet: row.get("snippet")?,
        is_read: row.get("is_read")?,
        is_starred: row.get("is_starred")?,
        is_draft: row.get("is_draft")?,
        has_attachments: row.get("has_attachments")?,
        smart_category: row.get("smart_category").ok().flatten(),
        is_pinned: row
            .get::<_, i64>("is_pinned")
            .map(|value| value != 0)
            .unwrap_or(false),
        snoozed_until: row.get("snoozed_until").ok().flatten(),
        reminder_at: row.get("reminder_at").ok().flatten(),
    })
}

use crate::decision_sync::journal::Stamp;

// ==========================================
// Snooze Commands
// ==========================================

#[no_mangle]
pub extern "C" fn MahoMailSnoozeEmail(
    email_id: *const c_char,
    snooze_until: *const c_char,
    callback: MahoMailReadCallback,
    user_data: *mut c_void,
) -> bool {
    accept_read_call(move || {
        let Ok(email_id) = non_empty(email_id, "email_id") else {
            return false;
        };
        let Ok(snooze_until) = non_empty(snooze_until, "snooze_until") else {
            return false;
        };
        accept_read(callback, user_data, move |ctx| {
            blocking_json(move || {
                let conn = ctx
                    .pool
                    .get()
                    .map_err(|e| MailFfiError::Pool(e.to_string()))?;
                conn.execute(
                    "UPDATE emails SET snoozed_until = ?1 WHERE id = ?2",
                    params![snooze_until, email_id],
                )?;
                crate::decision_sync::journal::snooze(&conn, &email_id, Stamp::Now)?;
                Ok("{}".to_string())
            })
        })
    })
}

#[no_mangle]
pub extern "C" fn MahoMailUnsnoozeEmail(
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
                let conn = ctx
                    .pool
                    .get()
                    .map_err(|e| MailFfiError::Pool(e.to_string()))?;
                conn.execute(
                    "UPDATE emails SET snoozed_until = NULL WHERE id = ?1",
                    params![email_id],
                )?;
                crate::decision_sync::journal::snooze(&conn, &email_id, Stamp::Now)?;
                Ok("{}".to_string())
            })
        })
    })
}

#[no_mangle]
pub extern "C" fn MahoMailListSnoozedEmails(
    account_id: *const c_char,
    callback: MahoMailReadCallback,
    user_data: *mut c_void,
) -> bool {
    accept_read_call(move || {
        let account_id = match opt_c_string(account_id, "account_id") {
            Ok(val) => val,
            Err(_) => return false,
        };
        accept_read(callback, user_data, move |ctx| {
            blocking_json(move || {
                let conn = ctx
                    .pool
                    .get()
                    .map_err(|e| MailFfiError::Pool(e.to_string()))?;
                if let Some(ref aid) = account_id {
                    let mut s = conn.prepare(
                        "SELECT id, account_id, folder_id, uid, message_id, subject, from_address, from_name,
                                date, snippet, is_read, is_starred, is_draft, has_attachments,
                                smart_category, is_pinned, snoozed_until, reminder_at
                         FROM emails
                         WHERE snoozed_until IS NOT NULL AND account_id = ?1
                         ORDER BY snoozed_until ASC",
                    )?;
                    let rows = s
                        .query_map(params![aid], map_email_summary)?
                        .collect::<rusqlite::Result<Vec<_>>>()?;
                    Ok(rows)
                } else {
                    let mut s = conn.prepare(
                        "SELECT id, account_id, folder_id, uid, message_id, subject, from_address, from_name,
                                date, snippet, is_read, is_starred, is_draft, has_attachments,
                                smart_category, is_pinned, snoozed_until, reminder_at
                         FROM emails
                         WHERE snoozed_until IS NOT NULL
                         ORDER BY snoozed_until ASC",
                    )?;
                    let rows = s
                        .query_map([], map_email_summary)?
                        .collect::<rusqlite::Result<Vec<_>>>()?;
                    Ok(rows)
                }
            })
        })
    })
}

// ==========================================
// Reminders Commands
// ==========================================

#[no_mangle]
pub extern "C" fn MahoMailSetReminder(
    email_id: *const c_char,
    reminder_at: *const c_char,
    callback: MahoMailReadCallback,
    user_data: *mut c_void,
) -> bool {
    accept_read_call(move || {
        let Ok(email_id) = non_empty(email_id, "email_id") else {
            return false;
        };
        let Ok(reminder_at) = non_empty(reminder_at, "reminder_at") else {
            return false;
        };
        accept_read(callback, user_data, move |ctx| {
            blocking_json(move || {
                let conn = ctx
                    .pool
                    .get()
                    .map_err(|e| MailFfiError::Pool(e.to_string()))?;
                conn.execute(
                    "UPDATE emails SET reminder_at = ?1 WHERE id = ?2",
                    params![reminder_at, email_id],
                )?;
                crate::decision_sync::journal::reminder(&conn, &email_id, Stamp::Now)?;
                Ok("{}".to_string())
            })
        })
    })
}

#[no_mangle]
pub extern "C" fn MahoMailClearReminder(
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
                let conn = ctx
                    .pool
                    .get()
                    .map_err(|e| MailFfiError::Pool(e.to_string()))?;
                conn.execute(
                    "UPDATE emails SET reminder_at = NULL WHERE id = ?1",
                    params![email_id],
                )?;
                crate::decision_sync::journal::reminder(&conn, &email_id, Stamp::Now)?;
                Ok("{}".to_string())
            })
        })
    })
}

#[no_mangle]
pub extern "C" fn MahoMailListReminders(
    account_id: *const c_char,
    callback: MahoMailReadCallback,
    user_data: *mut c_void,
) -> bool {
    accept_read_call(move || {
        let account_id = match opt_c_string(account_id, "account_id") {
            Ok(val) => val,
            Err(_) => return false,
        };
        accept_read(callback, user_data, move |ctx| {
            blocking_json(move || {
                let conn = ctx
                    .pool
                    .get()
                    .map_err(|e| MailFfiError::Pool(e.to_string()))?;
                if let Some(ref aid) = account_id {
                    let mut s = conn.prepare(
                        "SELECT id, account_id, folder_id, uid, message_id, subject, from_address, from_name,
                                date, snippet, is_read, is_starred, is_draft, has_attachments,
                                smart_category, is_pinned, snoozed_until, reminder_at
                         FROM emails
                         WHERE reminder_at IS NOT NULL AND account_id = ?1
                         ORDER BY reminder_at ASC",
                    )?;
                    let rows = s
                        .query_map(params![aid], map_email_summary)?
                        .collect::<rusqlite::Result<Vec<_>>>()?;
                    Ok(rows)
                } else {
                    let mut s = conn.prepare(
                        "SELECT id, account_id, folder_id, uid, message_id, subject, from_address, from_name,
                                date, snippet, is_read, is_starred, is_draft, has_attachments,
                                smart_category, is_pinned, snoozed_until, reminder_at
                         FROM emails
                         WHERE reminder_at IS NOT NULL
                         ORDER BY reminder_at ASC",
                    )?;
                    let rows = s
                        .query_map([], map_email_summary)?
                        .collect::<rusqlite::Result<Vec<_>>>()?;
                    Ok(rows)
                }
            })
        })
    })
}

// ==========================================
// Mute Commands
// ==========================================

#[derive(Debug, Serialize, Deserialize)]
pub struct MutedThread {
    pub id: String,
    pub account_id: String,
    pub thread_id: String,
    pub created_at: String,
}

/// The owner's note on one message, or `null` when it has none.
#[derive(Debug, Serialize)]
pub struct EmailNote {
    pub body: String,
    pub updated_at: String,
}

fn note_key(db: &rusqlite::Connection, email_id: &str) -> Result<(String, String)> {
    Ok(db.query_row(
        "SELECT account_id, COALESCE(NULLIF(message_id, ''), id) FROM emails WHERE id = ?1",
        params![email_id],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?)
}

pub(crate) fn email_note(db: &rusqlite::Connection, email_id: &str) -> Result<Option<EmailNote>> {
    let (account_id, message_id) = note_key(db, email_id)?;
    match db.query_row(
        "SELECT body, updated_at FROM email_notes WHERE account_id = ?1 AND message_id = ?2",
        params![account_id, message_id],
        |row| {
            Ok(EmailNote {
                body: row.get(0)?,
                updated_at: row.get(1)?,
            })
        },
    ) {
        Ok(note) => Ok(Some(note)),
        Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

/// Stores `body` as the message's note; a blank body removes the note.
pub(crate) fn set_email_note(
    db: &rusqlite::Connection,
    email_id: &str,
    body: &str,
) -> Result<Option<EmailNote>> {
    let (account_id, message_id) = note_key(db, email_id)?;
    if body.trim().is_empty() {
        db.execute(
            "DELETE FROM email_notes WHERE account_id = ?1 AND message_id = ?2",
            params![account_id, message_id],
        )?;
        return Ok(None);
    }
    db.execute(
        "INSERT INTO email_notes (account_id, message_id, body) VALUES (?1, ?2, ?3)
         ON CONFLICT(account_id, message_id) DO UPDATE SET body = excluded.body,
             updated_at = strftime('%Y-%m-%dT%H:%M:%SZ', 'now')",
        params![account_id, message_id, body],
    )?;
    email_note(db, email_id)
}

#[no_mangle]
pub extern "C" fn MahoMailGetEmailNote(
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
                let conn = ctx
                    .pool
                    .get()
                    .map_err(|e| MailFfiError::Pool(e.to_string()))?;
                email_note(&conn, &email_id)
            })
        })
    })
}

#[no_mangle]
pub extern "C" fn MahoMailSetEmailNote(
    email_id: *const c_char,
    body: *const c_char,
    callback: MahoMailReadCallback,
    user_data: *mut c_void,
) -> bool {
    accept_read_call(move || {
        let Ok(email_id) = non_empty(email_id, "email_id") else {
            return false;
        };
        let Ok(body) = c_string(body, "body") else {
            return false;
        };
        accept_read(callback, user_data, move |ctx| {
            blocking_json(move || {
                let conn = ctx
                    .pool
                    .get()
                    .map_err(|e| MailFfiError::Pool(e.to_string()))?;
                set_email_note(&conn, &email_id, &body)
            })
        })
    })
}

#[no_mangle]
pub extern "C" fn MahoMailMuteThread(
    account_id: *const c_char,
    message_id: *const c_char,
    callback: MahoMailReadCallback,
    user_data: *mut c_void,
) -> bool {
    accept_read_call(move || {
        let Ok(account_id) = non_empty(account_id, "account_id") else {
            return false;
        };
        let Ok(message_id) = non_empty(message_id, "message_id") else {
            return false;
        };
        accept_read(callback, user_data, move |ctx| {
            blocking_json(move || {
                let conn = ctx
                    .pool
                    .get()
                    .map_err(|e| MailFfiError::Pool(e.to_string()))?;
                let id = Uuid::new_v4().to_string();
                conn.execute(
                    "INSERT OR IGNORE INTO muted_threads (id, account_id, thread_id) VALUES (?1, ?2, ?3)",
                    params![id, account_id, message_id],
                )?;
                crate::decision_sync::journal::mute(&conn, &account_id, &message_id, Stamp::Now)?;
                Ok("{}".to_string())
            })
        })
    })
}

#[no_mangle]
pub extern "C" fn MahoMailUnmuteThread(
    account_id: *const c_char,
    message_id: *const c_char,
    callback: MahoMailReadCallback,
    user_data: *mut c_void,
) -> bool {
    accept_read_call(move || {
        let Ok(account_id) = non_empty(account_id, "account_id") else {
            return false;
        };
        let Ok(message_id) = non_empty(message_id, "message_id") else {
            return false;
        };
        accept_read(callback, user_data, move |ctx| {
            blocking_json(move || {
                let conn = ctx
                    .pool
                    .get()
                    .map_err(|e| MailFfiError::Pool(e.to_string()))?;
                conn.execute(
                    "DELETE FROM muted_threads WHERE account_id = ?1 AND thread_id = ?2",
                    params![account_id, message_id],
                )?;
                crate::decision_sync::journal::mute(&conn, &account_id, &message_id, Stamp::Now)?;
                Ok("{}".to_string())
            })
        })
    })
}

#[no_mangle]
pub extern "C" fn MahoMailIsThreadMuted(
    account_id: *const c_char,
    message_id: *const c_char,
    callback: MahoMailReadCallback,
    user_data: *mut c_void,
) -> bool {
    accept_read_call(move || {
        let Ok(account_id) = non_empty(account_id, "account_id") else {
            return false;
        };
        let Ok(message_id) = non_empty(message_id, "message_id") else {
            return false;
        };
        accept_read(callback, user_data, move |ctx| {
            blocking_json(move || {
                let conn = ctx
                    .pool
                    .get()
                    .map_err(|e| MailFfiError::Pool(e.to_string()))?;
                let count: i64 = conn.query_row(
                    "SELECT COUNT(*) FROM muted_threads WHERE account_id = ?1 AND thread_id = ?2",
                    params![account_id, message_id],
                    |row| row.get(0),
                )?;
                Ok(count > 0)
            })
        })
    })
}

#[no_mangle]
pub extern "C" fn MahoMailListMutedThreads(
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
                let mut stmt = conn.prepare(
                    "SELECT id, account_id, thread_id, created_at FROM muted_threads WHERE account_id = ?1 ORDER BY created_at DESC",
                )?;
                let rows = stmt
                    .query_map(params![account_id], |row| {
                        Ok(MutedThread {
                            id: row.get("id")?,
                            account_id: row.get("account_id")?,
                            thread_id: row.get("thread_id")?,
                            created_at: row.get("created_at")?,
                        })
                    })?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                Ok(rows)
            })
        })
    })
}

#[no_mangle]
pub extern "C" fn MahoMailFilterMutedMessageIds(
    account_id: *const c_char,
    message_ids_json: *const c_char,
    callback: MahoMailReadCallback,
    user_data: *mut c_void,
) -> bool {
    accept_read_call(move || {
        let Ok(account_id) = non_empty(account_id, "account_id") else {
            return false;
        };
        let Ok(raw_message_ids) = c_string(message_ids_json, "message_ids_json") else {
            return false;
        };
        let Ok(message_ids) = serde_json::from_str::<Vec<String>>(&raw_message_ids) else {
            return false;
        };
        accept_read(callback, user_data, move |ctx| {
            blocking_json(move || {
                let conn = ctx
                    .pool
                    .get()
                    .map_err(|e| MailFfiError::Pool(e.to_string()))?;
                let muted: std::collections::HashSet<String> = {
                    let mut stmt =
                        conn.prepare("SELECT thread_id FROM muted_threads WHERE account_id = ?1")?;
                    let rows = stmt.query_map([&account_id], |row| row.get::<_, String>(0))?;
                    rows.filter_map(|r| r.ok()).collect()
                };
                let filtered: Vec<String> = message_ids
                    .into_iter()
                    .filter(|id| !muted.contains(id))
                    .collect();
                Ok(filtered)
            })
        })
    })
}

// ==========================================
// Pin/Unpin Commands
// ==========================================

#[no_mangle]
pub extern "C" fn MahoMailPinEmail(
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
                let conn = ctx
                    .pool
                    .get()
                    .map_err(|e| MailFfiError::Pool(e.to_string()))?;
                conn.execute(
                    "UPDATE emails SET is_pinned = 1 WHERE id = ?1",
                    params![email_id],
                )?;
                Ok("{}".to_string())
            })
        })
    })
}

#[no_mangle]
pub extern "C" fn MahoMailUnpinEmail(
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
                let conn = ctx
                    .pool
                    .get()
                    .map_err(|e| MailFfiError::Pool(e.to_string()))?;
                conn.execute(
                    "UPDATE emails SET is_pinned = 0 WHERE id = ?1",
                    params![email_id],
                )?;
                Ok("{}".to_string())
            })
        })
    })
}

#[no_mangle]
pub extern "C" fn MahoMailListPinnedEmails(
    account_id: *const c_char,
    callback: MahoMailReadCallback,
    user_data: *mut c_void,
) -> bool {
    accept_read_call(move || {
        let account_id = match opt_c_string(account_id, "account_id") {
            Ok(val) => val,
            Err(_) => return false,
        };
        accept_read(callback, user_data, move |ctx| {
            blocking_json(move || {
                let conn = ctx
                    .pool
                    .get()
                    .map_err(|e| MailFfiError::Pool(e.to_string()))?;
                if let Some(ref aid) = account_id {
                    let mut s = conn.prepare(
                        "SELECT id, account_id, folder_id, uid, message_id, subject, from_address, from_name,
                                date, snippet, is_read, is_starred, is_draft, has_attachments,
                                smart_category, is_pinned, snoozed_until, reminder_at
                         FROM emails
                         WHERE is_pinned = 1 AND account_id = ?1
                         ORDER BY date DESC",
                    )?;
                    let rows = s
                        .query_map(params![aid], map_email_summary)?
                        .collect::<rusqlite::Result<Vec<_>>>()?;
                    Ok(rows)
                } else {
                    let mut s = conn.prepare(
                        "SELECT id, account_id, folder_id, uid, message_id, subject, from_address, from_name,
                                date, snippet, is_read, is_starred, is_draft, has_attachments,
                                smart_category, is_pinned, snoozed_until, reminder_at
                         FROM emails
                         WHERE is_pinned = 1
                         ORDER by date DESC",
                    )?;
                    let rows = s
                        .query_map([], map_email_summary)?
                        .collect::<rusqlite::Result<Vec<_>>>()?;
                    Ok(rows)
                }
            })
        })
    })
}

// ==========================================
// Mail Rules Commands
// ==========================================

#[derive(Debug, Serialize, Deserialize, Clone, PartialEq, Eq)]
pub struct RuleCondition {
    pub field: String,
    pub operator: String,
    pub value: String,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct RuleAction {
    #[serde(rename = "type")]
    pub action_type: String,
    pub value: Option<String>,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct MailRule {
    pub id: String,
    pub account_id: String,
    pub name: String,
    pub priority: i64,
    pub is_enabled: bool,
    pub conditions: Vec<RuleCondition>,
    pub actions: Vec<RuleAction>,
    pub stop_processing: bool,
    pub created_at: String,
    pub updated_at: String,
    /// Bumped when the conditions or actions change.
    pub revision: i64,
}

#[derive(Debug, Deserialize)]
pub struct CreateRuleRequest {
    pub account_id: String,
    pub name: String,
    pub conditions: Vec<RuleCondition>,
    pub actions: Vec<RuleAction>,
    pub stop_processing: Option<bool>,
}

#[derive(Debug, Deserialize)]
pub struct UpdateRuleRequest {
    pub id: String,
    pub name: Option<String>,
    pub is_enabled: Option<bool>,
    pub conditions: Option<Vec<RuleCondition>>,
    pub actions: Option<Vec<RuleAction>>,
    pub stop_processing: Option<bool>,
}

fn map_rule(row: &rusqlite::Row) -> rusqlite::Result<MailRule> {
    let conditions_json: String = row.get("conditions_json")?;
    let actions_json: String = row.get("actions_json")?;
    let is_enabled: i64 = row.get("is_enabled")?;
    let stop_processing: i64 = row.get("stop_processing")?;

    let conditions: Vec<RuleCondition> = serde_json::from_str(&conditions_json).map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(5, rusqlite::types::Type::Text, Box::new(e))
    })?;
    let actions: Vec<RuleAction> = serde_json::from_str(&actions_json).map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(6, rusqlite::types::Type::Text, Box::new(e))
    })?;

    Ok(MailRule {
        id: row.get("id")?,
        account_id: row.get("account_id")?,
        name: row.get("name")?,
        priority: row.get("priority")?,
        is_enabled: is_enabled != 0,
        conditions,
        actions,
        stop_processing: stop_processing != 0,
        created_at: row.get("created_at")?,
        updated_at: row.get("updated_at")?,
        revision: row.get("revision")?,
    })
}

#[no_mangle]
pub extern "C" fn MahoMailCreateMailRule(
    request_json: *const c_char,
    callback: MahoMailReadCallback,
    user_data: *mut c_void,
) -> bool {
    accept_read_call(move || {
        let Ok(raw) = c_string(request_json, "request_json") else {
            return false;
        };
        let Ok(rule) = serde_json::from_str::<CreateRuleRequest>(&raw) else {
            return false;
        };
        accept_read(callback, user_data, move |ctx| {
            blocking_json(move || {
                let conn = ctx
                    .pool
                    .get()
                    .map_err(|e| MailFfiError::Pool(e.to_string()))?;
                let id = Uuid::new_v4().to_string();
                let conditions_json = serde_json::to_string(&rule.conditions)?;
                let actions_json = serde_json::to_string(&rule.actions)?;
                let stop = if rule.stop_processing.unwrap_or(false) {
                    1
                } else {
                    0
                };

                let max_priority: i64 = conn
                    .query_row(
                        "SELECT COALESCE(MAX(priority), -1) FROM mail_rules WHERE account_id = ?1",
                        params![rule.account_id],
                        |row| row.get(0),
                    )
                    .unwrap_or(-1);

                conn.execute(
                    "INSERT INTO mail_rules (id, account_id, name, priority, conditions_json, actions_json, stop_processing)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                    params![
                        id,
                        rule.account_id,
                        rule.name,
                        max_priority + 1,
                        conditions_json,
                        actions_json,
                        stop,
                    ],
                )?;

                crate::decision_sync::journal::rule(&conn, &id, false, Stamp::Now)?;

                let created = conn.query_row(
                    "SELECT id, account_id, name, priority, is_enabled, conditions_json, actions_json, stop_processing, created_at, updated_at, revision
                     FROM mail_rules WHERE id = ?1",
                    params![id],
                    map_rule,
                )?;
                Ok(created)
            })
        })
    })
}

#[no_mangle]
pub extern "C" fn MahoMailUpdateMailRule(
    request_json: *const c_char,
    callback: MahoMailReadCallback,
    user_data: *mut c_void,
) -> bool {
    accept_read_call(move || {
        let Ok(raw) = c_string(request_json, "request_json") else {
            return false;
        };
        let Ok(rule) = serde_json::from_str::<UpdateRuleRequest>(&raw) else {
            return false;
        };
        accept_read(callback, user_data, move |ctx| {
            blocking_json(move || {
                let conn = ctx
                    .pool
                    .get()
                    .map_err(|e| MailFfiError::Pool(e.to_string()))?;

                let (old_conditions, old_actions): (String, String) = conn
                    .query_row(
                        "SELECT conditions_json, actions_json FROM mail_rules WHERE id = ?1",
                        params![rule.id],
                        |row| Ok((row.get(0)?, row.get(1)?)),
                    )
                    .map_err(|_| {
                        MailFfiError::Core(ferryx_mail_core::error::AppError::NotFound(
                            "Rule not found".to_string(),
                        ))
                    })?;

                let mut set_clauses: Vec<String> = Vec::new();
                let mut param_values: Vec<rusqlite::types::Value> = Vec::new();
                let mut behaviour_changed = false;

                if let Some(ref name) = rule.name {
                    set_clauses.push("name = ?".to_string());
                    param_values.push(rusqlite::types::Value::Text(name.clone()));
                }
                if let Some(is_enabled) = rule.is_enabled {
                    set_clauses.push("is_enabled = ?".to_string());
                    param_values.push(rusqlite::types::Value::Integer(if is_enabled {
                        1
                    } else {
                        0
                    }));
                }
                if let Some(ref conditions) = rule.conditions {
                    let json = serde_json::to_string(conditions)?;
                    behaviour_changed |= json != old_conditions;
                    set_clauses.push("conditions_json = ?".to_string());
                    param_values.push(rusqlite::types::Value::Text(json));
                }
                if let Some(ref actions) = rule.actions {
                    let json = serde_json::to_string(actions)?;
                    behaviour_changed |= json != old_actions;
                    set_clauses.push("actions_json = ?".to_string());
                    param_values.push(rusqlite::types::Value::Text(json));
                }
                if let Some(stop) = rule.stop_processing {
                    set_clauses.push("stop_processing = ?".to_string());
                    param_values.push(rusqlite::types::Value::Integer(if stop { 1 } else { 0 }));
                }

                if behaviour_changed {
                    set_clauses.push("revision = revision + 1".to_string());
                }

                if !set_clauses.is_empty() {
                    set_clauses.push("updated_at = datetime('now')".to_string());
                    let sql = format!(
                        "UPDATE mail_rules SET {} WHERE id = ?",
                        set_clauses.join(", ")
                    );
                    param_values.push(rusqlite::types::Value::Text(rule.id.clone()));
                    let params_refs: Vec<&dyn rusqlite::types::ToSql> = param_values
                        .iter()
                        .map(|v| v as &dyn rusqlite::types::ToSql)
                        .collect();
                    conn.execute(&sql, params_refs.as_slice())?;
                    crate::decision_sync::journal::rule(&conn, &rule.id, false, Stamp::Now)?;
                }

                let updated = conn.query_row(
                    "SELECT id, account_id, name, priority, is_enabled, conditions_json, actions_json, stop_processing, created_at, updated_at, revision
                     FROM mail_rules WHERE id = ?1",
                    params![rule.id],
                    map_rule,
                )?;
                Ok(updated)
            })
        })
    })
}

#[no_mangle]
pub extern "C" fn MahoMailDeleteMailRule(
    rule_id: *const c_char,
    callback: MahoMailReadCallback,
    user_data: *mut c_void,
) -> bool {
    accept_read_call(move || {
        let Ok(rule_id) = non_empty(rule_id, "rule_id") else {
            return false;
        };
        accept_read(callback, user_data, move |ctx| {
            blocking_json(move || {
                let conn = ctx
                    .pool
                    .get()
                    .map_err(|e| MailFfiError::Pool(e.to_string()))?;
                crate::decision_sync::journal::rule(&conn, &rule_id, true, Stamp::Now)?;
                conn.execute("DELETE FROM mail_rules WHERE id = ?1", params![rule_id])?;
                Ok("{}".to_string())
            })
        })
    })
}

#[no_mangle]
pub extern "C" fn MahoMailListMailRules(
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
                let mut stmt = conn.prepare(
                    "SELECT id, account_id, name, priority, is_enabled, conditions_json, actions_json, stop_processing, created_at, updated_at, revision
                     FROM mail_rules WHERE account_id = ?1 ORDER BY priority ASC",
                )?;
                let rows = stmt
                    .query_map(params![account_id], map_rule)?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                Ok(rows)
            })
        })
    })
}

#[no_mangle]
pub extern "C" fn MahoMailReorderMailRules(
    account_id: *const c_char,
    rule_ids_json: *const c_char,
    callback: MahoMailReadCallback,
    user_data: *mut c_void,
) -> bool {
    accept_read_call(move || {
        let Ok(account_id) = non_empty(account_id, "account_id") else {
            return false;
        };
        let Ok(raw_rule_ids) = c_string(rule_ids_json, "rule_ids_json") else {
            return false;
        };
        let Ok(rule_ids) = serde_json::from_str::<Vec<String>>(&raw_rule_ids) else {
            return false;
        };
        accept_read(callback, user_data, move |ctx| {
            blocking_json(move || {
                let mut conn = ctx
                    .pool
                    .get()
                    .map_err(|e| MailFfiError::Pool(e.to_string()))?;
                let tx = conn.transaction()?;
                for (idx, rule_id) in rule_ids.iter().enumerate() {
                    tx.execute(
                        "UPDATE mail_rules SET priority = ?1, updated_at = datetime('now') WHERE id = ?2 AND account_id = ?3",
                        params![idx as i64, rule_id, account_id],
                    )?;
                    crate::decision_sync::journal::rule(&tx, rule_id, false, Stamp::Now)?;
                }
                tx.commit()?;
                Ok("{}".to_string())
            })
        })
    })
}

/// What one enabled rule does to whether a new Inbox message is announced, for code that
/// cannot run the rules itself (the iOS notification extension).
#[derive(Debug, Serialize, Deserialize, Clone, PartialEq, Eq)]
pub struct AlertFilterRule {
    pub conditions: Vec<RuleCondition>,
    /// `Some(true)` moves the message out of the Inbox, `Some(false)` back into it.
    pub moves: Option<bool>,
    /// The read state the rule leaves; read mail is not announced.
    pub read: Option<bool>,
    /// No later rule runs: `stop_processing`, or the message was trashed.
    pub stops: bool,
}

/// The account's rules as far as they matter to an alert, in priority order; empty when none
/// can keep a message from being announced.
pub fn alert_filter_rules(
    conn: &rusqlite::Connection,
    account_id: &str,
) -> Result<Vec<AlertFilterRule>> {
    let mut statement = conn.prepare(
        "SELECT id, account_id, name, priority, is_enabled, conditions_json, actions_json, stop_processing, created_at, updated_at, revision
         FROM mail_rules WHERE account_id = ?1 AND is_enabled = 1 ORDER BY priority ASC",
    )?;
    let rules = statement
        .query_map(params![account_id], map_rule)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    // Whether the named folder is outside the Inbox; `None` when there is no such folder.
    let outside_inbox = |sql: &str, name: &str| -> rusqlite::Result<Option<bool>> {
        let mut statement = conn.prepare(sql)?;
        let mut rows = statement.query(params![account_id, name])?;
        let folder_type = rows
            .next()?
            .map(|row| row.get::<_, String>(0))
            .transpose()?;
        Ok(folder_type.map(|kind| !kind.eq_ignore_ascii_case("inbox")))
    };
    let mut published = Vec::new();
    for rule in rules {
        if rule.conditions.is_empty() {
            continue;
        }
        let (mut moves, mut read, mut stops) = (None, None, rule.stop_processing);
        for action in &rule.actions {
            match action.action_type.as_str() {
                "mark_read" => read = Some(true),
                "mark_unread" => read = Some(false),
                "move_to_folder" => {
                    if let Some(name) = &action.value {
                        moves = outside_inbox(
                            "SELECT folder_type FROM folders WHERE account_id = ?1
                             AND (LOWER(name) = LOWER(?2) OR LOWER(path) = LOWER(?2)) LIMIT 1",
                            name,
                        )?
                        .or(moves);
                    }
                }
                // Without a Trash folder the delete is skipped and the message is announced.
                "delete" => {
                    if outside_inbox(
                        "SELECT folder_type FROM folders WHERE account_id = ?1
                         AND folder_type = ?2 LIMIT 1",
                        "trash",
                    )?
                    .is_some()
                    {
                        (moves, stops) = (Some(true), true);
                        break;
                    }
                }
                _ => {}
            }
        }
        if moves.is_some() || read.is_some() || stops {
            published.push(AlertFilterRule {
                conditions: rule.conditions,
                moves,
                read,
                stops,
            });
        }
    }
    let hides = |rule: &AlertFilterRule| rule.moves == Some(true) || rule.read == Some(true);
    if !published.iter().any(hides) {
        published.clear();
    }
    Ok(published)
}

#[cfg(test)]
mod alert_filter_tests {
    use super::*;

    #[test]
    fn only_rules_that_can_hide_an_alert_are_published() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        ferryx_mail_core::db::migrations::run_migrations(&conn).unwrap();
        conn.execute_batch(
            r#"INSERT INTO accounts (id, email, display_name, auth_type, imap_host, smtp_host, username)
             VALUES ('a', 'a@example.com', 'A', 'password', 'imap.example.com', 'smtp.example.com', 'a@example.com');
             INSERT INTO mail_rules (id, account_id, name, priority, conditions_json, actions_json)
             VALUES ('star', 'a', 'star', 0, '[{"field":"from","operator":"equals","value":"s@x"}]', '[{"type":"add_star","value":null}]'),
                    ('del', 'a', 'del', 1, '[{"field":"subject","operator":"contains","value":"ad"}]', '[{"type":"delete","value":null}]');"#,
        )
        .unwrap();
        // No Trash folder: the delete never happens, so nothing can hide an alert.
        assert!(alert_filter_rules(&conn, "a").unwrap().is_empty());

        conn.execute_batch(
            "INSERT INTO folders (id, account_id, name, path, folder_type)
             VALUES ('t', 'a', 'Trash', 'Trash', 'trash');",
        )
        .unwrap();
        let rules = alert_filter_rules(&conn, "a").unwrap();
        assert_eq!(rules.len(), 1);
        assert_eq!(
            (rules[0].moves, rules[0].read, rules[0].stops),
            (Some(true), None, true)
        );
    }
}

pub fn load_enabled_rules(
    conn: &rusqlite::Connection,
    account_id: &str,
) -> std::result::Result<Vec<MailRule>, ferryx_mail_core::error::AppError> {
    let mut stmt = conn
        .prepare(
            "SELECT id, account_id, name, priority, is_enabled, conditions_json, actions_json, stop_processing, created_at, updated_at, revision
             FROM mail_rules WHERE account_id = ?1 AND is_enabled = 1 ORDER BY priority ASC",
        )
        .map_err(ferryx_mail_core::error::AppError::Database)?;
    let rules = stmt
        .query_map(params![account_id], map_rule)
        .map_err(ferryx_mail_core::error::AppError::Database)?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(ferryx_mail_core::error::AppError::Database);
    rules
}

pub fn evaluate_loaded_rules_for_email_in_tx(
    conn: &rusqlite::Connection,
    account_id: &str,
    email_id: &str,
    rules: &[MailRule],
    prefetched_email: Option<&EmailForRules>,
) -> std::result::Result<bool, ferryx_mail_core::error::AppError> {
    if rules.is_empty() {
        return Ok(false);
    }

    let loaded_email;
    let email = match prefetched_email {
        Some(e) => e,
        None => match load_email_for_rules(conn, account_id, email_id) {
            Ok(e) => {
                loaded_email = e;
                &loaded_email
            }
            Err(ferryx_mail_core::error::AppError::Database(
                rusqlite::Error::QueryReturnedNoRows,
            )) => {
                log::warn!(
                    "evaluate_rules_for_email: email {} not found, skipping",
                    email_id
                );
                return Ok(false);
            }
            Err(error) => return Err(error),
        },
    };

    let mut trashed = false;
    for rule in rules {
        if rule.conditions.is_empty() {
            continue;
        }

        let all_match = rule.conditions.iter().all(|c| check_condition(c, email));
        if !all_match {
            continue;
        }

        let origin = RuleOrigin {
            rule_id: rule.id.clone(),
            rule_revision: rule.revision,
            message_key: rule_message_key(conn, account_id, email_id)?,
        };
        let mut email_deleted = false;
        if claim_rule_execution(conn, account_id, &origin)? {
            let mut skipped = false;
            for action in &rule.actions {
                match execute_action(conn, email_id, action, &origin)? {
                    ActionOutcome::Applied => {}
                    ActionOutcome::Skipped => skipped = true,
                    ActionOutcome::Trashed => {
                        email_deleted = true;
                        break;
                    }
                }
            }
            // With nothing left to deliver the execution is complete already.
            if !skipped {
                complete_rule_execution(conn, account_id, &origin)?;
            }
        } else {
            // This message already had this rule revision applied, for example
            // before it was moved back. Keep the chain behaviour, repeat nothing.
            // Without a Trash folder the delete never happened, so the message
            // is still announced.
            email_deleted = rule.actions.iter().any(|a| a.action_type == "delete")
                && trash_folder(conn, account_id)?.is_some();
        }

        trashed |= email_deleted;
        if email_deleted || rule.stop_processing {
            break;
        }
    }

    Ok(trashed)
}

pub fn evaluate_rules_for_email_in_tx(
    conn: &rusqlite::Connection,
    account_id: &str,
    email_id: &str,
) -> std::result::Result<bool, ferryx_mail_core::error::AppError> {
    let rules = load_enabled_rules(conn, account_id)?;
    evaluate_loaded_rules_for_email_in_tx(conn, account_id, email_id, &rules, None)
}

pub fn evaluate_rules_for_email(
    db: &rusqlite::Connection,
    account_id: &str,
    email_id: &str,
) -> std::result::Result<(), ferryx_mail_core::error::AppError> {
    let transaction = db.unchecked_transaction()?;
    evaluate_rules_for_email_in_tx(&transaction, account_id, email_id)?;
    transaction.commit()?;
    Ok(())
}

/// The execution a rule-generated mail intent belongs to. It travels in the
/// intent's payload so replay can re-read the server item and record completion.
#[derive(Debug, Clone)]
pub(crate) struct RuleOrigin {
    pub(crate) rule_id: String,
    pub(crate) rule_revision: i64,
    pub(crate) message_key: String,
}

impl RuleOrigin {
    pub(crate) fn from_payload(payload: &serde_json::Value) -> Option<Self> {
        Some(Self {
            rule_id: payload.get("rule_id")?.as_str()?.to_string(),
            rule_revision: payload.get("rule_revision")?.as_i64()?,
            message_key: payload.get("message_key")?.as_str()?.to_string(),
        })
    }
}

/// Identifies a message across moves: its Message-ID, or the provider's remote
/// ID (mailbox, UIDVALIDITY, UID) when it has none.
fn rule_message_key(
    db: &rusqlite::Connection,
    account_id: &str,
    email_id: &str,
) -> std::result::Result<String, ferryx_mail_core::error::AppError> {
    db.query_row(
        "SELECT CASE
            WHEN COALESCE(e.message_id, '') <> '' THEN 'mid:' || e.message_id
            WHEN COALESCE(e.uid, 0) > 0
                THEN 'uid:' || COALESCE(f.uid_validity, 0) || ':' || e.uid || ':' || f.path
            ELSE 'local:' || e.id END
         FROM emails e JOIN folders f ON f.id = e.folder_id AND f.account_id = e.account_id
         WHERE e.id = ?1 AND e.account_id = ?2",
        params![email_id, account_id],
        |row| row.get(0),
    )
    .map_err(ferryx_mail_core::error::AppError::Database)
}

/// Records that `origin` runs now; `false` when it already ran.
fn claim_rule_execution(
    db: &rusqlite::Connection,
    account_id: &str,
    origin: &RuleOrigin,
) -> std::result::Result<bool, ferryx_mail_core::error::AppError> {
    let inserted = db.execute(
        "INSERT OR IGNORE INTO mail_rule_executions (account_id, message_key, rule_id, rule_revision)
         VALUES (?1, ?2, ?3, ?4)",
        params![account_id, origin.message_key, origin.rule_id, origin.rule_revision],
    )?;
    Ok(inserted == 1)
}

/// Marks an execution complete once none of its intents is still queued.
pub(crate) fn complete_rule_execution(
    db: &rusqlite::Connection,
    account_id: &str,
    origin: &RuleOrigin,
) -> std::result::Result<(), ferryx_mail_core::error::AppError> {
    db.execute(
        "UPDATE mail_rule_executions SET completed_at = datetime('now')
         WHERE account_id = ?1 AND message_key = ?2 AND rule_id = ?3 AND rule_revision = ?4
           AND completed_at IS NULL
           AND NOT EXISTS (
               SELECT 1 FROM pending_mutations
               WHERE account_id = ?1
                 AND payload_json IS NOT NULL
                 AND json_valid(payload_json)
                 AND json_extract(payload_json, '$.message_key') = ?2
                 AND json_extract(payload_json, '$.rule_id') = ?3
                 AND json_extract(payload_json, '$.rule_revision') = ?4
           )",
        params![
            account_id,
            origin.message_key,
            origin.rule_id,
            origin.rule_revision
        ],
    )?;
    Ok(())
}

#[derive(Debug, Clone)]
pub struct EmailForRules {
    pub from_address: String,
    pub to_addresses: String,
    pub subject: String,
    pub body_text: Option<String>,
    pub has_attachments: bool,
}

fn load_email_for_rules(
    db: &rusqlite::Connection,
    account_id: &str,
    email_id: &str,
) -> std::result::Result<EmailForRules, ferryx_mail_core::error::AppError> {
    db.query_row(
        "SELECT from_address, to_addresses, subject, body_text, has_attachments FROM emails WHERE id = ?1 AND account_id = ?2",
        params![email_id, account_id],
        |row| {
            let has_att: i64 = row.get(4)?;
            Ok(EmailForRules {
                from_address: row.get(0)?,
                to_addresses: row.get(1)?,
                subject: row.get(2)?,
                body_text: row.get(3)?,
                has_attachments: has_att != 0,
            })
        },
    )
    .map_err(ferryx_mail_core::error::AppError::Database)
}

fn check_condition(condition: &RuleCondition, email: &EmailForRules) -> bool {
    if condition.field == "to" {
        let addresses: Vec<String> = serde_json::from_str(&email.to_addresses).unwrap_or_default();
        return addresses
            .iter()
            .any(|addr| match_field_value(addr, &condition.operator, &condition.value));
    }

    let field_value = match condition.field.as_str() {
        "from" => Some(email.from_address.as_str()),
        "subject" => Some(email.subject.as_str()),
        "body" => email.body_text.as_deref(),
        "has_attachment" => {
            let expected = condition.value.to_lowercase() == "true";
            return email.has_attachments == expected;
        }
        _ => None,
    };

    let field_value = match field_value {
        Some(v) => v,
        None => return false,
    };

    match_field_value(field_value, &condition.operator, &condition.value)
}

fn match_field_value(field_value: &str, operator: &str, value: &str) -> bool {
    let field_lower = field_value.to_lowercase();
    let value_lower = value.to_lowercase();

    match operator {
        "contains" => field_lower.contains(&value_lower),
        "not_contains" => !field_lower.contains(&value_lower),
        "equals" => field_lower == value_lower,
        "not_equals" => field_lower != value_lower,
        "starts_with" => field_lower.starts_with(&value_lower),
        "ends_with" => field_lower.ends_with(&value_lower),
        "matches_regex" => {
            log::warn!(
                "matches_regex operator used but regex crate not available — treating as contains"
            );
            field_lower.contains(&value_lower)
        }
        _ => false,
    }
}

fn get_email_scope(
    db: &rusqlite::Connection,
    email_id: &str,
) -> std::result::Result<(String, String, i64), ferryx_mail_core::error::AppError> {
    db.query_row(
        "SELECT e.account_id, f.path, COALESCE(e.uid, 0) FROM emails e JOIN folders f
         ON e.folder_id=f.id AND e.account_id=f.account_id WHERE e.id=?1",
        params![email_id],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )
    .map_err(ferryx_mail_core::error::AppError::Database)
}

/// The account's Trash folder as `(id, path)`.
fn trash_folder(
    db: &rusqlite::Connection,
    account_id: &str,
) -> std::result::Result<Option<(String, String)>, ferryx_mail_core::error::AppError> {
    let found = db.query_row(
        "SELECT id, path FROM folders WHERE account_id = ?1 AND folder_type = 'trash' LIMIT 1",
        params![account_id],
        |row| Ok((row.get(0)?, row.get(1)?)),
    );
    match found {
        Ok(folder) => Ok(Some(folder)),
        Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
        Err(e) => Err(ferryx_mail_core::error::AppError::Database(e)),
    }
}

/// What one rule action did.
enum ActionOutcome {
    Applied,
    /// The message left for Trash; no later action or rule applies.
    Trashed,
    /// A delete that could not run because the account has no Trash folder. A
    /// rule never deletes permanently, so the message stays.
    Skipped,
}

/// Queues the server side of a rule action, tagged with its execution.
#[allow(clippy::too_many_arguments)]
fn queue_rule_intent(
    db: &rusqlite::Connection,
    email_id: &str,
    account_id: &str,
    uid: i64,
    folder_path: &str,
    mutation_type: &str,
    target_folder: Option<&str>,
    origin: &RuleOrigin,
) -> std::result::Result<(), ferryx_mail_core::error::AppError> {
    if uid <= 0 {
        return Ok(());
    }
    let message_id: Option<String> = db.query_row(
        "SELECT NULLIF(message_id, '') FROM emails WHERE id = ?1",
        params![email_id],
        |row| row.get(0),
    )?;
    let queued = ferryx_mail_core::services::offline_queue::queue_mutation_with_payload(
        db,
        account_id,
        uid,
        folder_path,
        mutation_type,
        target_folder,
        Some(&serde_json::json!({
            "rule_id": origin.rule_id,
            "rule_revision": origin.rule_revision,
            "message_key": origin.message_key,
            "message_id": message_id,
        })),
    );
    match queued {
        // The account cannot change its server: the rule acts on the local copy only.
        Err(ferryx_mail_core::error::AppError::Unsupported(_)) => Ok(()),
        other => other,
    }
}

/// Moves a message for a rule. A message already in the target, or already in
/// Trash (possibly moved there by another device), is left where it is.
fn relocate_for_rule(
    db: &rusqlite::Connection,
    email_id: &str,
    target_folder_id: &str,
    target_path: &str,
    origin: &RuleOrigin,
) -> std::result::Result<(), ferryx_mail_core::error::AppError> {
    let (account_id, source_path, uid) = get_email_scope(db, email_id)?;
    let source_type: String = db.query_row(
        "SELECT f.folder_type FROM emails e JOIN folders f ON f.id = e.folder_id WHERE e.id = ?1",
        params![email_id],
        |row| row.get(0),
    )?;
    if source_path == target_path || source_type == "trash" {
        return Ok(());
    }
    // The intent keeps the pre-move mailbox and UID read above.
    ferryx_mail_core::services::email::move_email(db, email_id, target_folder_id)?;
    queue_rule_intent(
        db,
        email_id,
        &account_id,
        uid,
        &source_path,
        "move",
        Some(target_path),
        origin,
    )
}

fn execute_action(
    db: &rusqlite::Connection,
    email_id: &str,
    action: &RuleAction,
    origin: &RuleOrigin,
) -> std::result::Result<ActionOutcome, ferryx_mail_core::error::AppError> {
    if matches!(
        action.action_type.as_str(),
        "mark_read" | "mark_unread" | "add_star" | "remove_star"
    ) {
        db.execute(
            "UPDATE folders SET reconciliation_version=reconciliation_version+1
            WHERE id=(SELECT folder_id FROM emails WHERE id=?1)",
            [email_id],
        )?;
    }
    match action.action_type.as_str() {
        "mark_read" => {
            let (account_id, folder_path, uid) = get_email_scope(db, email_id)?;
            db.execute(
                "UPDATE emails SET is_read = 1 WHERE id = ?1",
                params![email_id],
            )?;
            queue_rule_intent(
                db,
                email_id,
                &account_id,
                uid,
                &folder_path,
                "mark_read",
                None,
                origin,
            )?;
        }
        "mark_unread" => {
            let (account_id, folder_path, uid) = get_email_scope(db, email_id)?;
            db.execute(
                "UPDATE emails SET is_read = 0 WHERE id = ?1",
                params![email_id],
            )?;
            queue_rule_intent(
                db,
                email_id,
                &account_id,
                uid,
                &folder_path,
                "mark_unread",
                None,
                origin,
            )?;
        }
        "add_star" => {
            let (account_id, folder_path, uid) = get_email_scope(db, email_id)?;
            db.execute(
                "UPDATE emails SET is_starred = 1 WHERE id = ?1",
                params![email_id],
            )?;
            queue_rule_intent(
                db,
                email_id,
                &account_id,
                uid,
                &folder_path,
                "star",
                None,
                origin,
            )?;
        }
        "remove_star" => {
            let (account_id, folder_path, uid) = get_email_scope(db, email_id)?;
            db.execute(
                "UPDATE emails SET is_starred = 0 WHERE id = ?1",
                params![email_id],
            )?;
            queue_rule_intent(
                db,
                email_id,
                &account_id,
                uid,
                &folder_path,
                "unstar",
                None,
                origin,
            )?;
        }
        "delete" => {
            let (account_id, _, _) = get_email_scope(db, email_id)?;
            return match trash_folder(db, &account_id)? {
                Some((trash_id, trash_path)) => {
                    relocate_for_rule(db, email_id, &trash_id, &trash_path, origin)?;
                    Ok(ActionOutcome::Trashed)
                }
                None => {
                    log::warn!("rule delete skipped: account {account_id} has no Trash folder");
                    Ok(ActionOutcome::Skipped)
                }
            };
        }
        "move_to_folder" => {
            let folder_name = action.value.as_deref().ok_or_else(|| {
                ferryx_mail_core::error::AppError::Validation(
                    "move_to_folder action missing target folder name".to_string(),
                )
            })?;
            let (account_id, _, _) = get_email_scope(db, email_id)?;
            let target_result: rusqlite::Result<(String, String)> = db.query_row(
                "SELECT f.id, f.path FROM folders f
                 WHERE f.account_id = ?1 AND (LOWER(f.name) = LOWER(?2) OR LOWER(f.path) = LOWER(?2))
                 LIMIT 1",
                params![&account_id, folder_name],
                |row| Ok((row.get(0)?, row.get(1)?)),
            );
            match target_result {
                Ok((target_folder_id, target_canonical_path)) => {
                    relocate_for_rule(
                        db,
                        email_id,
                        &target_folder_id,
                        &target_canonical_path,
                        origin,
                    )?;
                }
                Err(rusqlite::Error::QueryReturnedNoRows) => {
                    return Err(ferryx_mail_core::error::AppError::NotFound(format!(
                        "Target folder '{folder_name}' not found for account {account_id}"
                    )));
                }
                Err(e) => return Err(ferryx_mail_core::error::AppError::Database(e)),
            }
        }
        _ => {
            log::warn!("Unknown rule action type: {}", action.action_type);
        }
    }
    Ok(ActionOutcome::Applied)
}

// ==========================================
// Labels Commands
// ==========================================

#[derive(Debug, Serialize, Deserialize)]
pub struct Label {
    pub id: String,
    pub account_id: String,
    pub name: String,
    pub color: String,
    pub created_at: String,
}

#[derive(Debug, Deserialize)]
pub struct CreateLabelRequest {
    pub account_id: String,
    pub name: String,
    pub color: Option<String>,
}

fn map_label(row: &rusqlite::Row) -> rusqlite::Result<Label> {
    Ok(Label {
        id: row.get("id")?,
        account_id: row.get("account_id")?,
        name: row.get("name")?,
        color: row.get("color")?,
        created_at: row.get("created_at")?,
    })
}

#[no_mangle]
pub extern "C" fn MahoMailListLabels(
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
                let mut stmt = conn.prepare(
                    "SELECT id, account_id, name, color, created_at FROM labels WHERE account_id = ?1 ORDER BY name ASC",
                )?;
                let rows = stmt
                    .query_map(params![account_id], map_label)?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                Ok(rows)
            })
        })
    })
}

#[no_mangle]
pub extern "C" fn MahoMailCreateLabel(
    request_json: *const c_char,
    callback: MahoMailReadCallback,
    user_data: *mut c_void,
) -> bool {
    accept_read_call(move || {
        let Ok(raw) = c_string(request_json, "request_json") else {
            return false;
        };
        let Ok(request) = serde_json::from_str::<CreateLabelRequest>(&raw) else {
            return false;
        };
        accept_read(callback, user_data, move |ctx| {
            blocking_json(move || {
                let conn = ctx
                    .pool
                    .get()
                    .map_err(|e| MailFfiError::Pool(e.to_string()))?;
                let id = Uuid::new_v4().to_string();
                let color = request.color.unwrap_or_else(|| "#3b82f6".to_string());
                conn.execute(
                    "INSERT INTO labels (id, account_id, name, color) VALUES (?1, ?2, ?3, ?4)",
                    params![id, request.account_id, request.name, color],
                )?;

                let label = conn.query_row(
                    "SELECT id, account_id, name, color, created_at FROM labels WHERE id = ?1",
                    params![id],
                    map_label,
                )?;
                Ok(label)
            })
        })
    })
}

#[no_mangle]
pub extern "C" fn MahoMailDeleteLabel(
    id: *const c_char,
    callback: MahoMailReadCallback,
    user_data: *mut c_void,
) -> bool {
    accept_read_call(move || {
        let Ok(id) = non_empty(id, "id") else {
            return false;
        };
        accept_read(callback, user_data, move |ctx| {
            blocking_json(move || {
                let conn = ctx
                    .pool
                    .get()
                    .map_err(|e| MailFfiError::Pool(e.to_string()))?;
                conn.execute("DELETE FROM labels WHERE id = ?1", params![id])?;
                Ok("{}".to_string())
            })
        })
    })
}

#[no_mangle]
pub extern "C" fn MahoMailAddLabelToEmail(
    email_id: *const c_char,
    label_id: *const c_char,
    callback: MahoMailReadCallback,
    user_data: *mut c_void,
) -> bool {
    accept_read_call(move || {
        let Ok(email_id) = non_empty(email_id, "email_id") else {
            return false;
        };
        let Ok(label_id) = non_empty(label_id, "label_id") else {
            return false;
        };
        accept_read(callback, user_data, move |ctx| {
            blocking_json(move || {
                let conn = ctx
                    .pool
                    .get()
                    .map_err(|e| MailFfiError::Pool(e.to_string()))?;
                conn.execute(
                    "INSERT OR IGNORE INTO email_labels (email_id, label_id) VALUES (?1, ?2)",
                    params![email_id, label_id],
                )?;
                Ok("{}".to_string())
            })
        })
    })
}

#[no_mangle]
pub extern "C" fn MahoMailRemoveLabelFromEmail(
    email_id: *const c_char,
    label_id: *const c_char,
    callback: MahoMailReadCallback,
    user_data: *mut c_void,
) -> bool {
    accept_read_call(move || {
        let Ok(email_id) = non_empty(email_id, "email_id") else {
            return false;
        };
        let Ok(label_id) = non_empty(label_id, "label_id") else {
            return false;
        };
        accept_read(callback, user_data, move |ctx| {
            blocking_json(move || {
                let conn = ctx
                    .pool
                    .get()
                    .map_err(|e| MailFfiError::Pool(e.to_string()))?;
                conn.execute(
                    "DELETE FROM email_labels WHERE email_id = ?1 AND label_id = ?2",
                    params![email_id, label_id],
                )?;
                Ok("{}".to_string())
            })
        })
    })
}

#[no_mangle]
pub extern "C" fn MahoMailListEmailLabels(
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
                let conn = ctx
                    .pool
                    .get()
                    .map_err(|e| MailFfiError::Pool(e.to_string()))?;
                let mut stmt = conn.prepare(
                    "SELECT l.id, l.account_id, l.name, l.color, l.created_at
                     FROM labels l
                     INNER JOIN email_labels el ON el.label_id = l.id
                     WHERE el.email_id = ?1
                     ORDER BY l.name ASC",
                )?;
                let rows = stmt
                    .query_map(params![email_id], map_label)?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                Ok(rows)
            })
        })
    })
}

// ==========================================
// Saved Searches Commands
// ==========================================

#[no_mangle]
pub extern "C" fn MahoMailSaveSearch(
    name: *const c_char,
    query: *const c_char,
    account_id: *const c_char,
    callback: MahoMailReadCallback,
    user_data: *mut c_void,
) -> bool {
    accept_read_call(move || {
        let Ok(name) = non_empty(name, "name") else {
            return false;
        };
        let Ok(query) = non_empty(query, "query") else {
            return false;
        };
        let account_id = match opt_c_string(account_id, "account_id") {
            Ok(val) => val,
            Err(_) => return false,
        };
        accept_read(callback, user_data, move |ctx| {
            blocking_json(move || {
                let conn = ctx
                    .pool
                    .get()
                    .map_err(|e| MailFfiError::Pool(e.to_string()))?;
                let result = ferryx_mail_core::services::saved_search::save_search(
                    &conn,
                    &name,
                    &query,
                    account_id.as_deref(),
                )?;
                Ok(result)
            })
        })
    })
}

#[no_mangle]
pub extern "C" fn MahoMailListSavedSearches(
    account_id: *const c_char,
    callback: MahoMailReadCallback,
    user_data: *mut c_void,
) -> bool {
    accept_read_call(move || {
        let account_id = match opt_c_string(account_id, "account_id") {
            Ok(val) => val,
            Err(_) => return false,
        };
        accept_read(callback, user_data, move |ctx| {
            blocking_json(move || {
                let conn = ctx
                    .pool
                    .get()
                    .map_err(|e| MailFfiError::Pool(e.to_string()))?;
                let result = ferryx_mail_core::services::saved_search::list_saved_searches(
                    &conn,
                    account_id.as_deref(),
                )?;
                Ok(result)
            })
        })
    })
}

#[no_mangle]
pub extern "C" fn MahoMailDeleteSavedSearch(
    id: *const c_char,
    callback: MahoMailReadCallback,
    user_data: *mut c_void,
) -> bool {
    accept_read_call(move || {
        let Ok(id) = non_empty(id, "id") else {
            return false;
        };
        accept_read(callback, user_data, move |ctx| {
            blocking_json(move || {
                let conn = ctx
                    .pool
                    .get()
                    .map_err(|e| MailFfiError::Pool(e.to_string()))?;
                ferryx_mail_core::services::saved_search::delete_saved_search(&conn, &id)?;
                Ok("{}".to_string())
            })
        })
    })
}

// ==========================================
// Send Later Commands
// ==========================================

/// How far in the past a `scheduled_at` may be and still be accepted (as due now).
pub(crate) const SCHEDULE_PAST_GRACE_SECS: i64 = 5;

fn validate_scheduled_at(scheduled_at: &str) -> Result<()> {
    let dt = chrono::DateTime::parse_from_rfc3339(scheduled_at).map_err(|_| {
        MailFfiError::Core(ferryx_mail_core::error::AppError::Validation(
            "Invalid scheduled_at format, expected RFC 3339".to_string(),
        ))
    })?;
    // A short undo-send delay computed on another clock (the mobile app) may arrive a
    // moment late; such a send is simply due at once.
    if dt.with_timezone(&chrono::Utc)
        <= chrono::Utc::now() - chrono::Duration::seconds(SCHEDULE_PAST_GRACE_SECS)
    {
        return Err(MailFfiError::Core(
            ferryx_mail_core::error::AppError::Validation(
                "Scheduled time must be in the future".to_string(),
            ),
        ));
    }
    Ok(())
}

#[derive(Debug, Serialize, Deserialize)]
pub struct SendLaterRequest {
    pub account_id: String,
    pub to: Vec<String>,
    pub cc: Option<Vec<String>>,
    pub bcc: Option<Vec<String>>,
    pub subject: String,
    pub body_text: Option<String>,
    pub body_html: Option<String>,
    pub scheduled_at: String,
    pub attachments: Option<Vec<ferryx_mail_core::smtp_client::ComposeAttachment>>,
    pub read_receipt: Option<bool>,
    pub in_reply_to: Option<String>,
    pub references: Option<String>,
    #[serde(default)]
    pub mode: SendMode,
    /// Client-generated id of this schedule. Repeating it with equal content returns the row
    /// already made for it; different content, or a cancelled id, is refused. Not part of the
    /// content hash.
    #[serde(default, skip_serializing)]
    pub schedule_id: Option<String>,
}

/// Who releases a scheduled send once it is due.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SendMode {
    /// The scheduler sends it.
    #[default]
    Auto,
    /// Only the user's explicit send does.
    Confirm,
}

impl SendMode {
    fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Confirm => "confirm",
        }
    }
}

/// One scheduled send as the UI lists it.
///
/// `status` is the stored state: `pending`, `sending`, `sent`, `failed`, `uncertain`,
/// `cancelled`, `handing_off` (another device may own it) or `handed_off` (it does). `stuck` is true for a `sending` row that no task in this process is
/// delivering (a crash mid-attempt); such a row is never replayed automatically and can be
/// retried or cancelled. `last_error` carries the last attempt's error (also set on a
/// `pending` row that is waiting to retry after a network/auth failure, in which case
/// `scheduled_at` is the next attempt time). `retry_count` counts the attempts made.
#[derive(Debug, Serialize)]
pub struct SendLaterItem {
    pub id: String,
    pub account_id: String,
    pub to_addresses: String,
    pub cc_addresses: Option<String>,
    pub bcc_addresses: Option<String>,
    pub subject: String,
    pub body_html: Option<String>,
    pub body_text: Option<String>,
    pub scheduled_at: String,
    pub status: String,
    pub created_at: String,
    pub retry_count: i64,
    pub last_error: Option<String>,
    pub stuck: bool,
    /// `auto` or `confirm`, see [`SendMode`].
    pub mode: String,
    /// The id, device key and device name of a handoff, see [`handoff`].
    pub handoff_id: Option<String>,
    pub handoff_host: Option<String>,
    pub handoff_label: Option<String>,
}

const SEND_LATER_COLUMNS: &str = "id, account_id, to_addresses, cc_addresses, bcc_addresses, subject, body_html, body_text, scheduled_at, status, created_at, retry_count, last_error, mode, handoff_id, handoff_host, handoff_label";

/// Rows the list shows: everything that still needs the user's attention or will still go out.
const SEND_LATER_VISIBLE: &str =
    "status IN ('pending', 'sending', 'failed', 'uncertain', 'handing_off', 'handed_off')";

fn map_send_later_item(row: &rusqlite::Row) -> rusqlite::Result<SendLaterItem> {
    let id: String = row.get("id")?;
    let status: String = row.get("status")?;
    let stuck = status == "sending" && !scheduler_delivery::attempt_is_live(&id);
    Ok(SendLaterItem {
        id,
        account_id: row.get("account_id")?,
        to_addresses: row.get("to_addresses")?,
        cc_addresses: row.get("cc_addresses")?,
        bcc_addresses: row.get("bcc_addresses")?,
        subject: row.get("subject")?,
        body_html: row.get("body_html")?,
        body_text: row.get("body_text")?,
        scheduled_at: row.get("scheduled_at")?,
        status,
        created_at: row.get("created_at")?,
        retry_count: row.get("retry_count")?,
        last_error: row.get("last_error")?,
        stuck,
        mode: row.get("mode")?,
        handoff_id: row.get("handoff_id")?,
        handoff_host: row.get("handoff_host")?,
        handoff_label: row.get("handoff_label")?,
    })
}

fn send_later_item(conn: &rusqlite::Connection, id: &str) -> Result<SendLaterItem> {
    Ok(conn.query_row(
        &format!("SELECT {SEND_LATER_COLUMNS} FROM send_later WHERE id = ?1"),
        params![id],
        map_send_later_item,
    )?)
}

fn refused(reason: &str) -> MailFfiError {
    MailFfiError::Core(ferryx_mail_core::error::AppError::Validation(format!(
        "{}: {reason}",
        handoff::REFUSED
    )))
}

/// Writes one `send_later` row. With a `schedule_id` the call is idempotent, and the ledger
/// check and the insert are one transaction. `allow_overdue` is for a handoff, whose time may
/// have passed while it travelled: it is then due at once.
fn insert_scheduled(
    conn: &rusqlite::Connection,
    request: &SendLaterRequest,
    allow_overdue: bool,
) -> Result<SendLaterItem> {
    use rusqlite::OptionalExtension;
    use sha2::{Digest, Sha256};

    let tx = rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)?;
    let id = match &request.schedule_id {
        None => Uuid::new_v4().to_string(),
        Some(id) => {
            let hash = format!("{:x}", Sha256::digest(serde_json::to_vec(request)?));
            let known: Option<Option<String>> = tx
                .query_row(
                    "SELECT payload_hash FROM schedule_handoffs WHERE id = ?1",
                    [id],
                    |r| r.get(0),
                )
                .optional()?;
            match known {
                Some(None) => return Err(refused("this schedule was cancelled")),
                Some(Some(stored)) if stored != hash => {
                    return Err(refused("conflict: this schedule id has different content"))
                }
                // A row deleted with its account is not recreated: it may have been sent.
                Some(Some(_)) => {
                    return send_later_item(&tx, id)
                        .map_err(|_| refused("this schedule no longer exists"))
                }
                None => {
                    tx.execute(
                        "INSERT INTO schedule_handoffs (id, payload_hash) VALUES (?1, ?2)",
                        params![id, hash],
                    )?;
                }
            }
            id.clone()
        }
    };
    if allow_overdue {
        chrono::DateTime::parse_from_rfc3339(&request.scheduled_at)
            .map_err(|_| refused("scheduled_at is not RFC 3339"))?;
    } else {
        validate_scheduled_at(&request.scheduled_at)?;
    }
    let to_json = serde_json::to_string(&request.to)?;
    let cc_json = request.cc.as_ref().map(serde_json::to_string).transpose()?;
    let bcc_json = request
        .bcc
        .as_ref()
        .map(serde_json::to_string)
        .transpose()?;
    let attachments_json = request
        .attachments
        .as_ref()
        .map(serde_json::to_string)
        .transpose()?;
    let read_receipt: Option<i64> = request.read_receipt.map(i64::from);
    tx.execute(
        "INSERT INTO send_later (id, account_id, to_addresses, cc_addresses, bcc_addresses, subject, body_html, body_text, scheduled_at, attachments_json, read_receipt, in_reply_to, email_references, mode)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
        params![
            id,
            request.account_id,
            to_json,
            cc_json,
            bcc_json,
            request.subject,
            request.body_html,
            request.body_text,
            request.scheduled_at,
            attachments_json,
            read_receipt,
            request.in_reply_to,
            request.references,
            request.mode.as_str(),
        ],
    )?;
    let item = send_later_item(&tx, &id)?;
    tx.commit()?;
    Ok(item)
}

/// Records that `id`, handed to this device, may already have reached its recipient, before a
/// cancel or retry overwrites the status that said so.
fn mark_maybe_sent(conn: &rusqlite::Connection, id: &str, stuck: bool) -> Result<()> {
    conn.execute(
        "UPDATE schedule_handoffs SET maybe_sent = 1 WHERE id = ?1 AND EXISTS (
             SELECT 1 FROM send_later WHERE id = ?1
             AND (status = 'uncertain' OR (status = 'sending' AND ?2)))",
        params![id, stuck],
    )?;
    Ok(())
}

/// `ScheduleSend(request_json) -> SendLaterItem`.
///
/// `request_json` is a [`SendLaterRequest`]; `scheduled_at` is RFC 3339 and must not be more
/// than [`SCHEDULE_PAST_GRACE_SECS`] in the past. Short delays are supported (contract C5,
/// undo send): a send due within a minute gets its own timer and goes out on time instead of
/// at the next scheduler tick. Cancel with `CancelScheduledSend(id)` until it is claimed.
#[no_mangle]
pub extern "C" fn MahoMailScheduleSend(
    request_json: *const c_char,
    callback: MahoMailReadCallback,
    user_data: *mut c_void,
) -> bool {
    accept_read_call(move || {
        let Ok(raw) = c_string(request_json, "request_json") else {
            return false;
        };
        let Ok(request) = serde_json::from_str::<SendLaterRequest>(&raw) else {
            return false;
        };
        accept_read(callback, user_data, move |ctx| {
            let wake_ctx = std::sync::Arc::clone(&ctx);
            let scheduled_at = request.scheduled_at.clone();
            let insert = blocking_json(move || {
                let conn = ctx
                    .pool
                    .get()
                    .map_err(|e| MailFfiError::Pool(e.to_string()))?;
                insert_scheduled(&conn, &request, false)
            });
            Box::pin(async move {
                let json = insert.await?;
                wake_at(wake_ctx, &scheduled_at);
                Ok(json)
            })
        })
    })
}

/// Result of `CancelScheduledSend` and `RetryScheduledSend`.
#[derive(Debug, Serialize)]
pub struct SendLaterChange {
    /// Whether this call changed the row.
    pub changed: bool,
    /// Kept for older UIs that read `cancelled`; equals `changed` for a cancel.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cancelled: Option<bool>,
    /// The row's status after the call (`None` when the id is unknown).
    pub status: Option<String>,
}

fn send_later_status(conn: &rusqlite::Connection, id: &str) -> Result<Option<String>> {
    use rusqlite::OptionalExtension;
    Ok(conn
        .query_row(
            "SELECT status FROM send_later WHERE id = ?1",
            params![id],
            |r| r.get(0),
        )
        .optional()?)
}

/// Cancels `id` when it is `pending`, `failed`, `uncertain` or a stuck `sending` row (one no
/// task is delivering). A `sending` row whose attempt is live cannot be cancelled: the answer
/// has `changed: false, status: "sending"`, and the UI should tell the user it is already
/// going out.
pub(crate) fn cancel_scheduled_send(
    conn: &rusqlite::Connection,
    id: &str,
) -> Result<SendLaterChange> {
    let stuck = !scheduler_delivery::attempt_is_live(id);
    mark_maybe_sent(conn, id, stuck)?;
    let changed = conn.execute(
        "UPDATE send_later SET status = 'cancelled'
         WHERE id = ?1 AND (status IN ('pending', 'failed', 'uncertain') OR (status = 'sending' AND ?2))",
        params![id, stuck],
    )? > 0;
    Ok(SendLaterChange {
        changed,
        cancelled: Some(changed),
        status: send_later_status(conn, id)?,
    })
}

/// Puts a `failed`, `uncertain` or stuck `sending` row back in the queue, due now, with a
/// fresh attempt budget. Retrying an `uncertain` row may send the message twice; the UI must
/// say so before calling this.
pub(crate) fn retry_scheduled_send(
    conn: &rusqlite::Connection,
    id: &str,
    now: chrono::DateTime<chrono::Utc>,
) -> Result<SendLaterChange> {
    let stuck = !scheduler_delivery::attempt_is_live(id);
    mark_maybe_sent(conn, id, stuck)?;
    let changed = conn.execute(
        "UPDATE send_later SET status = 'pending', retry_count = 0, last_error = NULL, scheduled_at = ?3
         WHERE id = ?1 AND (status IN ('failed', 'uncertain') OR (status = 'sending' AND ?2))",
        params![id, stuck, now.to_rfc3339()],
    )? > 0;
    Ok(SendLaterChange {
        changed,
        cancelled: None,
        status: send_later_status(conn, id)?,
    })
}

/// `CancelScheduledSend(id) -> {changed, cancelled, status}`; see [`cancel_scheduled_send`].
#[no_mangle]
pub extern "C" fn MahoMailCancelScheduledSend(
    id: *const c_char,
    callback: MahoMailReadCallback,
    user_data: *mut c_void,
) -> bool {
    accept_read_call(move || {
        let Ok(id) = non_empty(id, "id") else {
            return false;
        };
        accept_read(callback, user_data, move |ctx| {
            blocking_json(move || {
                let conn = ctx
                    .pool
                    .get()
                    .map_err(|e| MailFfiError::Pool(e.to_string()))?;
                cancel_scheduled_send(&conn, &id)
            })
        })
    })
}

/// `RetryScheduledSend(id) -> {changed, status}`; see [`retry_scheduled_send`]. The send goes
/// out right away (its own timer), not at the next tick.
#[no_mangle]
pub extern "C" fn MahoMailRetryScheduledSend(
    id: *const c_char,
    callback: MahoMailReadCallback,
    user_data: *mut c_void,
) -> bool {
    accept_read_call(move || {
        let Ok(id) = non_empty(id, "id") else {
            return false;
        };
        accept_read(callback, user_data, move |ctx| {
            let wake_ctx = std::sync::Arc::clone(&ctx);
            let retry = blocking_json(move || {
                let conn = ctx
                    .pool
                    .get()
                    .map_err(|e| MailFfiError::Pool(e.to_string()))?;
                retry_scheduled_send(&conn, &id, chrono::Utc::now())
            });
            Box::pin(async move {
                let json = retry.await?;
                wake_at(wake_ctx, &chrono::Utc::now().to_rfc3339());
                Ok(json)
            })
        })
    })
}

/// Moves a still-pending send to another time. A row already claimed is left alone.
pub(crate) fn reschedule_scheduled_send(
    conn: &rusqlite::Connection,
    id: &str,
    scheduled_at: &str,
) -> Result<SendLaterChange> {
    validate_scheduled_at(scheduled_at)?;
    let changed = conn.execute(
        "UPDATE send_later SET scheduled_at = ?2, retry_count = 0, last_error = NULL
         WHERE id = ?1 AND status = 'pending'",
        params![id, scheduled_at],
    )? > 0;
    Ok(SendLaterChange {
        changed,
        cancelled: None,
        status: send_later_status(conn, id)?,
    })
}

/// `RescheduleScheduledSend(id, scheduled_at) -> {changed, status}`.
#[no_mangle]
pub extern "C" fn MahoMailRescheduleScheduledSend(
    id: *const c_char,
    scheduled_at: *const c_char,
    callback: MahoMailReadCallback,
    user_data: *mut c_void,
) -> bool {
    accept_read_call(move || {
        let Ok(id) = non_empty(id, "id") else {
            return false;
        };
        let Ok(scheduled_at) = non_empty(scheduled_at, "scheduled_at") else {
            return false;
        };
        accept_read(callback, user_data, move |ctx| {
            let wake_ctx = std::sync::Arc::clone(&ctx);
            let due = scheduled_at.clone();
            let change = blocking_json(move || {
                let conn = ctx
                    .pool
                    .get()
                    .map_err(|e| MailFfiError::Pool(e.to_string()))?;
                reschedule_scheduled_send(&conn, &id, &scheduled_at)
            });
            Box::pin(async move {
                let json = change.await?;
                wake_at(wake_ctx, &due);
                Ok(json)
            })
        })
    })
}

/// `SendScheduledNow(id) -> {changed, status}`: the explicit send of a `confirm` row. `changed`
/// is false when another tap already claimed it; `status` is the row's state afterwards.
#[no_mangle]
pub extern "C" fn MahoMailSendScheduledNow(
    id: *const c_char,
    callback: MahoMailReadCallback,
    user_data: *mut c_void,
) -> bool {
    accept_read_call(move || {
        let Ok(id) = non_empty(id, "id") else {
            return false;
        };
        accept_read(callback, user_data, move |ctx| {
            Box::pin(async move {
                let changed = scheduler_delivery::send_confirmed(&ctx, &id).await?;
                blocking_json(move || {
                    let conn = ctx
                        .pool
                        .get()
                        .map_err(|e| MailFfiError::Pool(e.to_string()))?;
                    Ok::<_, MailFfiError>(SendLaterChange {
                        changed,
                        cancelled: None,
                        status: send_later_status(&conn, &id)?,
                    })
                })
                .await
            })
        })
    })
}

/// `ListScheduledSends(account_id?) -> SendLaterItem[]`: pending, sending (live or stuck),
/// failed and uncertain rows, oldest due first. Sent and cancelled rows are not listed.
#[no_mangle]
pub extern "C" fn MahoMailListScheduledSends(
    account_id: *const c_char,
    callback: MahoMailReadCallback,
    user_data: *mut c_void,
) -> bool {
    accept_read_call(move || {
        let account_id = match opt_c_string(account_id, "account_id") {
            Ok(val) => val,
            Err(_) => return false,
        };
        accept_read(callback, user_data, move |ctx| {
            blocking_json(move || {
                let conn = ctx
                    .pool
                    .get()
                    .map_err(|e| MailFfiError::Pool(e.to_string()))?;
                list_scheduled_sends(&conn, account_id.as_deref())
            })
        })
    })
}

pub(crate) fn list_scheduled_sends(
    conn: &rusqlite::Connection,
    account_id: Option<&str>,
) -> Result<Vec<SendLaterItem>> {
    let mut s = conn.prepare(&format!(
        "SELECT {SEND_LATER_COLUMNS} FROM send_later
         WHERE (?1 IS NULL OR account_id = ?1) AND {SEND_LATER_VISIBLE}
         ORDER BY julianday(scheduled_at) ASC, id ASC"
    ))?;
    let rows = s
        .query_map(params![account_id], map_send_later_item)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

// ==========================================
// Scheduler Commands
// ==========================================

#[path = "scheduler_delivery.rs"]
mod scheduler_delivery;

#[path = "schedule_handoff.rs"]
pub mod handoff;

/// Reports a scheduler event through the backend's event callback (contract C1).
///
/// Wire encoding on the 4-string callback, which `host.rs` `on_event` maps to
/// `MailEvent::Scheduler { event, itemId, accountId, emailId, error }`:
/// `event_type = "scheduler"`, `account_id = accountId` (empty when none),
/// `provider = event` (`sendLaterSent` | `sendLaterFailed` | `sendLaterUncertain` |
/// `reminderTriggered` | `snoozeTriggered` | ...), and
/// `reason = {"itemId": String, "emailId": String|null, "error": String|null}` as JSON.
pub(crate) fn emit_scheduler_event(
    event: &str,
    item_id: &str,
    account_id: Option<&str>,
    email_id: Option<&str>,
    error: Option<&str>,
) {
    let payload = scheduler_event_payload(item_id, email_id, error);
    crate::ffi::emit_event("scheduler", account_id.unwrap_or(""), event, &payload);
}

/// The `reason` string of a scheduler event: `{"itemId", "emailId", "error"}`.
pub(crate) fn scheduler_event_payload(
    item_id: &str,
    email_id: Option<&str>,
    error: Option<&str>,
) -> String {
    serde_json::json!({
        "itemId": item_id,
        "emailId": email_id,
        "error": error,
    })
    .to_string()
}

/// The one scheduler loop of the process. `generation` names the loop allowed to run; a
/// loop whose generation is stale exits at its next tick, so stop-then-start never leaves
/// two loops ticking.
struct SchedulerSlot {
    task: Option<tokio::task::JoinHandle<()>>,
    /// Set once the daemon (`host::open`) owns the scheduler; from then on a UI stop request
    /// is ignored, because an unmounting mail window must not stop scheduled delivery.
    daemon_owned: bool,
}

static SCHEDULER: std::sync::Mutex<SchedulerSlot> = std::sync::Mutex::new(SchedulerSlot {
    task: None,
    daemon_owned: false,
});
static SCHEDULER_GENERATION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
const SCHEDULER_TICK: std::time::Duration = std::time::Duration::from_secs(30);

fn scheduler_slot() -> std::sync::MutexGuard<'static, SchedulerSlot> {
    match SCHEDULER.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

/// Starts the scheduler loop unless one is already running. Returns `Ok(true)` when this
/// call spawned the loop, `Ok(false)` when a live loop already existed.
fn ensure_scheduler(ctx: std::sync::Arc<crate::state::AppCtx>, daemon_owned: bool) -> Result<bool> {
    let mut slot = scheduler_slot();
    if daemon_owned {
        slot.daemon_owned = true;
    }
    if slot.task.as_ref().is_some_and(|task| !task.is_finished()) {
        return Ok(false);
    }
    let rt = crate::runtime::runtime()
        .ok_or_else(|| MailFfiError::Internal("tokio runtime unavailable".to_string()))?;
    let generation = SCHEDULER_GENERATION.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
    slot.task = Some(rt.spawn(scheduler_loop(ctx, generation)));
    Ok(true)
}

async fn scheduler_loop(ctx: std::sync::Arc<crate::state::AppCtx>, generation: u64) {
    use futures::future::FutureExt;
    let mut interval = tokio::time::interval(SCHEDULER_TICK);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        interval.tick().await;
        if SCHEDULER_GENERATION.load(std::sync::atomic::Ordering::SeqCst) != generation {
            break;
        }
        // A panicking tick must not end the daemon-owned loop for the rest of the process.
        let tick = std::panic::AssertUnwindSafe(async {
            if let Err(error) = run_scheduler_once(&ctx, chrono::Utc::now()).await {
                log::error!("Scheduler tick failed: {error}");
            }
            // Backstop for agent undo-window sends whose timer was lost.
            let now_ms = chrono::Utc::now().timestamp_millis();
            if let Err(error) = super::agent_send_delay::run_due(&ctx, now_ms).await {
                log::error!("Agent send queue sweep failed: {error}");
            }
        })
        .catch_unwind()
        .await;
        if tick.is_err() {
            log::error!("Scheduler tick panicked; the loop continues");
        }
    }
}

/// Starts the process's scheduler loop on behalf of the daemon (contract C2). Idempotent:
/// a second call, or a UI `StartScheduler`, never adds a loop. After this call a UI
/// `StopScheduler` is ignored. Returns `true` when this call spawned the loop.
///
/// Call it from `host::open` after `state::set_ctx` and after the event callbacks are
/// registered. It also delivers anything already due without waiting for the first tick.
pub(crate) fn start_scheduler(ctx: std::sync::Arc<crate::state::AppCtx>) -> bool {
    match ensure_scheduler(ctx, true) {
        Ok(spawned) => spawned,
        Err(error) => {
            log::error!("mail scheduler did not start: {error}");
            false
        }
    }
}

/// Stops a UI-started loop. Returns `false` (and keeps it running) when the daemon owns it.
fn stop_scheduler() -> bool {
    let mut slot = scheduler_slot();
    if slot.daemon_owned {
        log::info!("StopScheduler ignored: the daemon owns the mail scheduler");
        return false;
    }
    // The running loop sees the new generation at its next tick and exits; a tick already in
    // progress finishes, and row claims are atomic, so a quick restart cannot double-send.
    SCHEDULER_GENERATION.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    slot.task = None;
    true
}

#[cfg(test)]
pub(crate) fn scheduler_is_running() -> bool {
    scheduler_slot()
        .task
        .as_ref()
        .is_some_and(|task| !task.is_finished())
}

/// Stops the scheduler loop unconditionally on behalf of `host::stop_workers`.
pub(crate) fn stop_scheduler_for_host() {
    let mut slot = scheduler_slot();
    slot.daemon_owned = false;
    SCHEDULER_GENERATION.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    slot.task = None;
}

/// One lifecycle tick, also callable with a fixed instant for durable-work tests.
pub(crate) async fn run_scheduler_once(
    ctx: &crate::state::AppCtx,
    now: chrono::DateTime<chrono::Utc>,
) -> Result<()> {
    let now = now.to_rfc3339();
    let pool = ctx.pool.clone();
    let due = now.clone();
    // Database work stays off the async worker threads.
    let (snoozed, reminders) = tokio::task::spawn_blocking(move || -> Result<_> {
        let conn = pool.get().map_err(|e| MailFfiError::Pool(e.to_string()))?;
        let woken = |sql: &str| -> Result<Vec<(String, String)>> {
            let mut statement = conn.prepare(sql)?;
            let rows = statement
                .query_map([&due], |row| Ok((row.get(0)?, row.get(1)?)))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows)
        };
        let snoozed = woken(
            "UPDATE emails SET snoozed_until = NULL
             WHERE snoozed_until IS NOT NULL AND julianday(snoozed_until) <= julianday(?1)
             RETURNING id, account_id",
        )?;
        let reminders = woken(
            "UPDATE emails SET reminder_at = NULL
             WHERE reminder_at IS NOT NULL AND julianday(reminder_at) <= julianday(?1)
             RETURNING id, account_id",
        )?;
        Ok((snoozed, reminders))
    })
    .await
    .map_err(|e| MailFfiError::Internal(format!("scheduler database task: {e}")))??;
    for (email_id, account_id) in &snoozed {
        emit_scheduler_event(
            "snoozeTriggered",
            email_id,
            Some(account_id),
            Some(email_id),
            None,
        );
    }
    for (email_id, account_id) in &reminders {
        emit_scheduler_event(
            "reminderTriggered",
            email_id,
            Some(account_id),
            Some(email_id),
            None,
        );
    }
    scheduler_delivery::run(ctx, &now).await
}

/// Delivers scheduled sends as soon as they fall due instead of at the next 30 s tick, so a
/// short undo-send delay (contract C5) is honoured to the second. The tick stays the backstop.
fn wake_at(ctx: std::sync::Arc<crate::state::AppCtx>, scheduled_at: &str) {
    let Ok(at) = chrono::DateTime::parse_from_rfc3339(scheduled_at) else {
        return;
    };
    let delay = (at.with_timezone(&chrono::Utc) - chrono::Utc::now())
        .to_std()
        .unwrap_or_default();
    if delay > SCHEDULER_TICK * 2 {
        return;
    }
    let Some(rt) = crate::runtime::runtime() else {
        return;
    };
    rt.spawn(async move {
        tokio::time::sleep(delay + std::time::Duration::from_millis(50)).await;
        if let Err(error) = scheduler_delivery::run(&ctx, &chrono::Utc::now().to_rfc3339()).await {
            log::error!("Scheduled send wake-up failed: {error}");
        }
    });
}

#[no_mangle]
pub extern "C" fn MahoMailStartScheduler(
    callback: MahoMailReadCallback,
    user_data: *mut c_void,
) -> bool {
    accept_read_call(move || {
        accept_read(callback, user_data, move |ctx| {
            Box::pin(async move {
                ensure_scheduler(ctx, false)?;
                Ok("{}".to_string())
            })
        })
    })
}

#[no_mangle]
pub extern "C" fn MahoMailStopScheduler(
    callback: MahoMailReadCallback,
    user_data: *mut c_void,
) -> bool {
    accept_read_call(move || {
        accept_read(callback, user_data, move |_ctx| {
            blocking_json(move || {
                let stopped = stop_scheduler();
                Ok::<_, MailFfiError>(serde_json::json!({ "stopped": stopped }))
            })
        })
    })
}

// === [W-E] ===

fn apply_smart_categories(conn: &rusqlite::Connection, updates: &[(String, String)]) -> Result<()> {
    if updates.is_empty() {
        return Ok(());
    }
    let tx = conn.unchecked_transaction()?;
    {
        let mut stmt = tx.prepare_cached("UPDATE emails SET smart_category = ?1 WHERE id = ?2")?;
        for (id, category) in updates {
            let _ = stmt.execute(rusqlite::params![category, id]);
        }
    }
    tx.commit()?;
    Ok(())
}

#[no_mangle]
pub extern "C" fn MahoMailClassifyEmailsSmart(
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
                let pool = ctx.pool.clone();
                let emails = tokio::task::spawn_blocking(
                    move || -> Result<Vec<(String, String, String, String)>> {
                        let db = pool.get().map_err(|e| MailFfiError::Pool(e.to_string()))?;
                        let mut stmt = db
                            .prepare(
                                "SELECT id, from_address, subject, snippet FROM emails
                             WHERE account_id = ?1 AND smart_category IS NULL
                             LIMIT 200",
                            )
                            .map_err(|e| {
                                MailFfiError::Core(ferryx_mail_core::error::AppError::Database(e))
                            })?;

                        let rows = stmt
                            .query_map([&account_id], |row| {
                                Ok((
                                    row.get::<_, String>(0)?,
                                    row.get::<_, String>(1)?,
                                    row.get::<_, String>(2)?,
                                    row.get::<_, String>(3)?,
                                ))
                            })
                            .map_err(|e| {
                                MailFfiError::Core(ferryx_mail_core::error::AppError::Database(e))
                            })?;

                        let mut res = Vec::new();
                        for val in rows.flatten() {
                            res.push(val);
                        }
                        Ok(res)
                    },
                )
                .await
                .map_err(|e| MailFfiError::Internal(format!("classify fetch task: {e}")))??;

                if emails.is_empty() {
                    return Ok("{}".to_string());
                }

                let updates: Vec<(String, String)> = match try_ai_classify_impl(&ctx, &emails).await
                {
                    Ok(ai_results) => {
                        let classified_ids: std::collections::HashSet<&str> =
                            ai_results.iter().map(|(id, _)| id.as_str()).collect();
                        let mut remaining_updates = Vec::new();
                        for (id, from_addr, subject, _) in &emails {
                            if !classified_ids.contains(id.as_str()) {
                                remaining_updates.push((
                                    id.clone(),
                                    heuristic_classify(from_addr, subject).to_string(),
                                ));
                            }
                        }
                        let mut all = ai_results;
                        all.extend(remaining_updates);
                        all
                    }
                    Err(_) => emails
                        .iter()
                        .map(|(id, from_addr, subject, _)| {
                            (
                                id.clone(),
                                heuristic_classify(from_addr, subject).to_string(),
                            )
                        })
                        .collect(),
                };

                let pool = ctx.pool.clone();
                tokio::task::spawn_blocking(move || -> Result<()> {
                    let db = pool.get().map_err(|e| MailFfiError::Pool(e.to_string()))?;
                    apply_smart_categories(&db, &updates)
                })
                .await
                .map_err(|e| MailFfiError::Internal(format!("classify persist task: {e}")))??;

                Ok("{}".to_string())
            })
        })
    })
}

async fn try_ai_classify_impl(
    ctx: &crate::state::AppCtx,
    emails: &[(String, String, String, String)],
) -> Result<Vec<(String, String)>> {
    let batch_size = 20;
    let mut results = Vec::new();

    for chunk in emails.chunks(batch_size) {
        let email_list: Vec<String> = chunk
            .iter()
            .map(|(id, from, subject, snippet)| {
                format!(
                    "{{\"id\":\"{}\",\"from\":\"{}\",\"subject\":\"{}\",\"snippet\":\"{}\"}}",
                    id,
                    from.replace('"', "\\\""),
                    subject.replace('"', "\\\""),
                    snippet
                        .chars()
                        .take(80)
                        .collect::<String>()
                        .replace('"', "\\\"")
                )
            })
            .collect();

        let prompt = format!(
            "Classify each email into exactly one category: personal, notification, newsletter, promotion.\n\
             Return ONLY a JSON array of objects with \"id\" and \"category\" fields. No explanation.\n\
             Emails:\n[{}]",
            email_list.join(",")
        );

        let response = crate::ffi::ai_api::call_llm_internal(ctx, &prompt).await?;
        let trimmed = response.trim();
        let json_str = if let Some(start) = trimmed.find('[') {
            if let Some(end) = trimmed.rfind(']') {
                &trimmed[start..=end]
            } else {
                trimmed
            }
        } else {
            trimmed
        };

        if let Ok(parsed) = serde_json::from_str::<Vec<serde_json::Value>>(json_str) {
            for item in parsed {
                if let (Some(id), Some(category)) = (
                    item.get("id").and_then(|v| v.as_str()),
                    item.get("category").and_then(|v| v.as_str()),
                ) {
                    let normalized = match category.to_lowercase().as_str() {
                        "personal" | "notification" | "newsletter" | "promotion" => {
                            category.to_lowercase()
                        }
                        _ => continue,
                    };
                    results.push((id.to_string(), normalized));
                }
            }
        }
    }

    Ok(results)
}

pub(crate) fn heuristic_classify(from_address: &str, subject: &str) -> &'static str {
    let from_lower = from_address.to_lowercase();
    let subj_lower = subject.to_lowercase();

    if from_lower.contains("noreply")
        || from_lower.contains("no-reply")
        || from_lower.contains("notifications@")
        || from_lower.contains("alert@")
        || from_lower.contains("notify@")
        || subj_lower.contains("notification")
        || subj_lower.contains("alert:")
        || subj_lower.contains("security alert")
        || subj_lower.contains("password reset")
        || subj_lower.contains("verification code")
        || subj_lower.contains("confirm your")
    {
        return "notification";
    }

    if from_lower.contains("newsletter")
        || from_lower.contains("digest@")
        || from_lower.contains("weekly@")
        || from_lower.contains("updates@")
        || subj_lower.contains("newsletter")
        || subj_lower.contains("weekly digest")
        || subj_lower.contains("monthly update")
        || subj_lower.contains("unsubscribe")
    {
        return "newsletter";
    }

    if from_lower.contains("promo")
        || from_lower.contains("marketing@")
        || from_lower.contains("deals@")
        || from_lower.contains("offers@")
        || from_lower.contains("sales@")
        || subj_lower.contains("% off")
        || subj_lower.contains("limited time")
        || subj_lower.contains("free shipping")
        || subj_lower.contains("exclusive offer")
        || subj_lower.contains("deal")
        || subj_lower.contains("discount")
        || subj_lower.contains("coupon")
    {
        return "promotion";
    }

    "personal"
}

#[no_mangle]
pub extern "C" fn MahoMailListBySmartCategory(
    account_id: *const c_char,
    category: *const c_char,
    limit: i64,
    offset: i64,
    callback: MahoMailReadCallback,
    user_data: *mut c_void,
) -> bool {
    accept_read_call(move || {
        let account_id = if account_id.is_null() {
            None
        } else {
            non_empty(account_id, "account_id").ok()
        };
        let Ok(category) = non_empty(category, "category") else {
            return false;
        };
        accept_read(callback, user_data, move |ctx| {
            blocking_json(move || {
                let db = ctx
                    .pool
                    .get()
                    .map_err(|e| MailFfiError::Pool(e.to_string()))?;

                let mut sql = "SELECT id, account_id, folder_id, uid, message_id, subject, from_address, from_name,
                                      date, snippet, is_read, is_starred, is_draft, has_attachments,
                                      smart_category, is_pinned, snoozed_until, reminder_at
                               FROM emails
                               WHERE smart_category = ?1".to_string();

                let mut params: Vec<rusqlite::types::Value> =
                    vec![rusqlite::types::Value::Text(category)];

                if let Some(ref aid) = account_id {
                    sql.push_str(" AND account_id = ?2");
                    params.push(rusqlite::types::Value::Text(aid.clone()));
                } else {
                    sql.push_str(" AND (1=1 OR ?2 IS NULL)");
                    params.push(rusqlite::types::Value::Null);
                }

                sql.push_str(" ORDER BY date DESC LIMIT ?3 OFFSET ?4");
                params.push(rusqlite::types::Value::Integer(limit));
                params.push(rusqlite::types::Value::Integer(offset));

                let mut stmt = db.prepare(&sql).map_err(|e| {
                    MailFfiError::Core(ferryx_mail_core::error::AppError::Database(e))
                })?;
                let rows = stmt
                    .query_map(rusqlite::params_from_iter(params), map_email_summary)
                    .map_err(|e| {
                        MailFfiError::Core(ferryx_mail_core::error::AppError::Database(e))
                    })?;

                let mut res = Vec::new();
                for val in rows.flatten() {
                    res.push(val);
                }
                Ok(res)
            })
        })
    })
}

#[cfg(test)]
mod email_note_tests {
    use super::{email_note, set_email_note};

    #[test]
    fn a_note_follows_the_message_and_a_blank_body_removes_it() {
        let pool = crate::test_support::pool_with_seeded_data();
        let conn = pool.get().unwrap();
        assert!(email_note(&conn, "em1").unwrap().is_none());
        let saved = set_email_note(&conn, "em1", "call back Tuesday")
            .unwrap()
            .unwrap();
        assert_eq!(saved.body, "call back Tuesday");
        set_email_note(&conn, "em1", "call back Wednesday").unwrap();
        // Re-synced under a new row id, the same Message-ID still finds its note.
        conn.execute("UPDATE emails SET id = 'em1-resynced' WHERE id = 'em1'", [])
            .unwrap();
        assert_eq!(
            email_note(&conn, "em1-resynced").unwrap().unwrap().body,
            "call back Wednesday"
        );
        assert!(email_note(&conn, "em2").unwrap().is_none());
        assert!(set_email_note(&conn, "em1-resynced", "  ")
            .unwrap()
            .is_none());
        assert!(email_note(&conn, "em1-resynced").unwrap().is_none());
    }

    #[test]
    fn a_note_on_an_unknown_message_is_an_error() {
        let pool = crate::test_support::pool_with_seeded_data();
        let conn = pool.get().unwrap();
        assert!(set_email_note(&conn, "missing", "x").is_err());
    }

    #[test]
    fn smart_category_batch_updates_in_single_transaction() {
        let pool = crate::test_support::pool_with_seeded_data();
        let conn = pool.get().unwrap();
        let updates = vec![
            ("em1".to_string(), "personal".to_string()),
            ("em2".to_string(), "newsletter".to_string()),
        ];
        super::apply_smart_categories(&conn, &updates).unwrap();
        let cat1: Option<String> = conn
            .query_row(
                "SELECT smart_category FROM emails WHERE id = 'em1'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let cat2: Option<String> = conn
            .query_row(
                "SELECT smart_category FROM emails WHERE id = 'em2'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(cat1.as_deref(), Some("personal"));
        assert_eq!(cat2.as_deref(), Some("newsletter"));
        super::apply_smart_categories(&conn, &[]).unwrap();
    }
}

#[cfg(test)]
mod perf_rules_scheduler_tests {
    use super::{
        complete_rule_execution, evaluate_loaded_rules_for_email_in_tx,
        evaluate_rules_for_email_in_tx, load_enabled_rules, run_scheduler_once, EmailForRules,
        RuleOrigin,
    };

    #[test]
    fn hoisted_rules_match_uncached_semantics_and_skip_when_empty() {
        let pool = crate::test_support::pool_with_seeded_data();
        let conn = pool.get().unwrap();

        // Empty rules fast-path: skips DB lookup even for nonexistent email_id.
        let empty = load_enabled_rules(&conn, "acc1").unwrap();
        assert!(empty.is_empty());
        assert!(!evaluate_loaded_rules_for_email_in_tx(
            &conn,
            "acc1",
            "does-not-exist",
            &empty,
            None,
        )
        .unwrap());

        conn.execute(
            "INSERT INTO mail_rules (id, account_id, name, priority, is_enabled, conditions_json, actions_json, stop_processing)
             VALUES ('r1', 'acc1', 'Mark VIP read', 1, 1,
                     '[{\"field\":\"from\",\"operator\":\"contains\",\"value\":\"alerts@example.com\"}]',
                     '[{\"type\":\"mark_read\",\"value\":null}]', 1)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO mail_rules (id, account_id, name, priority, is_enabled, conditions_json, actions_json, stop_processing)
             VALUES ('r2', 'acc1', 'Disabled rule', 2, 0,
                     '[{\"field\":\"from\",\"operator\":\"contains\",\"value\":\"alerts@example.com\"}]',
                     '[{\"type\":\"delete\",\"value\":null}]', 1)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO emails (id, account_id, folder_id, uid, message_id, subject, from_address, to_addresses, date, snippet, is_read, is_starred, is_draft, has_attachments, raw_size)
             VALUES ('em-rule-1', 'acc1', 'fold1', 901, '<rule-1@example.com>', 'Alert', 'alerts@example.com', '[\"user@example.com\"]', '2026-01-01T00:00:00Z', 'Alert', 0, 0, 0, 0, 100)",
            [],
        )
        .unwrap();

        let rules = load_enabled_rules(&conn, "acc1").unwrap();
        assert_eq!(rules.len(), 1);
        assert_eq!(rules[0].id, "r1");

        let prefetched = EmailForRules {
            from_address: "alerts@example.com".to_string(),
            to_addresses: "[\"user@example.com\"]".to_string(),
            subject: "Alert".to_string(),
            body_text: None,
            has_attachments: false,
        };
        let trashed = evaluate_loaded_rules_for_email_in_tx(
            &conn,
            "acc1",
            "em-rule-1",
            &rules,
            Some(&prefetched),
        )
        .unwrap();
        assert!(!trashed);

        let is_read: bool = conn
            .query_row(
                "SELECT is_read FROM emails WHERE id = 'em-rule-1'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(is_read);
    }

    #[test]
    fn complete_rule_execution_tolerates_malformed_json_and_uses_rule_origin_index() {
        let pool = crate::test_support::pool_with_seeded_data();
        let conn = pool.get().unwrap();

        conn.execute(
            "INSERT INTO mail_rule_executions (account_id, message_key, rule_id, rule_revision)
             VALUES ('acc1', 'mid:test', 'r1', 1)",
            [],
        )
        .unwrap();
        // Malformed JSON + NULL payload must never cause json_extract errors.
        conn.execute(
            "INSERT INTO pending_mutations (id, account_id, email_uid, folder_path, mutation_type, payload_json)
             VALUES ('pm-bad', 'acc1', 1001, 'INBOX', 'mark_read', 'not-valid-json')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO pending_mutations (id, account_id, email_uid, folder_path, mutation_type, payload_json)
             VALUES ('pm-null', 'acc1', 1002, 'INBOX', 'star', NULL)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO pending_mutations (id, account_id, email_uid, folder_path, mutation_type, payload_json)
             VALUES ('pm-match', 'acc1', 1003, 'INBOX', 'mark_read',
                     '{\"message_key\":\"mid:test\",\"rule_id\":\"r1\",\"rule_revision\":1}')",
            [],
        )
        .unwrap();

        let origin = RuleOrigin {
            rule_id: "r1".to_string(),
            rule_revision: 1,
            message_key: "mid:test".to_string(),
        };

        // Matching pending mutation blocks completion.
        complete_rule_execution(&conn, "acc1", &origin).unwrap();
        let completed_before: Option<String> = conn
            .query_row(
                "SELECT completed_at FROM mail_rule_executions
                 WHERE account_id = 'acc1' AND message_key = 'mid:test' AND rule_id = 'r1' AND rule_revision = 1",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(completed_before.is_none());

        // Once matching pending mutation is removed, completion succeeds despite bad JSON rows.
        conn.execute("DELETE FROM pending_mutations WHERE id = 'pm-match'", [])
            .unwrap();
        complete_rule_execution(&conn, "acc1", &origin).unwrap();
        let completed_after: Option<String> = conn
            .query_row(
                "SELECT completed_at FROM mail_rule_executions
                 WHERE account_id = 'acc1' AND message_key = 'mid:test' AND rule_id = 'r1' AND rule_revision = 1",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(completed_after.is_some());
    }

    #[tokio::test]
    async fn scheduler_snooze_and_reminder_queries_use_partial_indexes() {
        let pool = crate::test_support::pool_with_seeded_data();
        {
            let conn = pool.get().unwrap();
            let plan_for = |sql: &str| -> String {
                let mut stmt = conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
                stmt.query_map([], |row| row.get::<_, String>(3))
                    .unwrap()
                    .collect::<Result<Vec<_>, _>>()
                    .unwrap()
                    .join(" | ")
            };
            let snooze_plan = plan_for(
                "UPDATE emails SET snoozed_until = NULL
                 WHERE snoozed_until IS NOT NULL AND julianday(snoozed_until) <= julianday('2026-12-30T12:00:00Z')
                 RETURNING id, account_id",
            );
            assert!(
                snooze_plan.contains("idx_emails_snoozed"),
                "expected idx_emails_snoozed in plan: {snooze_plan}"
            );
            let reminder_plan = plan_for(
                "UPDATE emails SET reminder_at = NULL
                 WHERE reminder_at IS NOT NULL AND julianday(reminder_at) <= julianday('2026-12-30T12:00:00Z')
                 RETURNING id, account_id",
            );
            assert!(
                reminder_plan.contains("idx_emails_reminder"),
                "expected idx_emails_reminder in plan: {reminder_plan}"
            );

            conn.execute(
                "UPDATE emails SET snoozed_until = '2026-01-01T00:00:00Z', reminder_at = '2026-01-01T00:00:00Z'
                 WHERE id = 'em1'",
                [],
            )
            .unwrap();
            conn.execute(
                "UPDATE emails SET snoozed_until = '2099-01-01T00:00:00Z', reminder_at = '2099-01-01T00:00:00Z'
                 WHERE id = 'em2'",
                [],
            )
            .unwrap();
        }

        let ctx = crate::test_support::ctx(pool.clone());
        let now = chrono::DateTime::parse_from_rfc3339("2026-12-30T12:00:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        run_scheduler_once(&ctx, now).await.unwrap();

        let conn = pool.get().unwrap();
        let (em1_snooze, em1_rem): (Option<String>, Option<String>) = conn
            .query_row(
                "SELECT snoozed_until, reminder_at FROM emails WHERE id = 'em1'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert!(em1_snooze.is_none());
        assert!(em1_rem.is_none());

        let (em2_snooze, em2_rem): (Option<String>, Option<String>) = conn
            .query_row(
                "SELECT snoozed_until, reminder_at FROM emails WHERE id = 'em2'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(em2_snooze.as_deref(), Some("2099-01-01T00:00:00Z"));
        assert_eq!(em2_rem.as_deref(), Some("2099-01-01T00:00:00Z"));
    }

    #[test]
    #[ignore = "10WH benchmark"]
    fn bench_10wh_hoisted_mail_rules_and_scheduler() {
        let pool = crate::test_support::pool_with_seeded_data();
        let conn = pool.get().unwrap();

        {
            let tx = conn.unchecked_transaction().unwrap();
            for r in 0..25 {
                tx.execute(
                    "INSERT INTO mail_rules (id, account_id, name, priority, is_enabled, conditions_json, actions_json, stop_processing)
                     VALUES (?1, 'acc1', ?2, ?3, 1,
                             '[{\"field\":\"from\",\"operator\":\"contains\",\"value\":\"nomatch-sender\"},{\"field\":\"subject\",\"operator\":\"contains\",\"value\":\"nomatch-subj\"}]',
                             '[{\"type\":\"mark_read\",\"value\":null}]', 0)",
                    rusqlite::params![format!("rule-{r}"), format!("Rule {r}"), r],
                )
                .unwrap();
            }
            for i in 0..1000_i64 {
                tx.execute(
                    "INSERT INTO emails (id, account_id, folder_id, uid, message_id, subject, from_address, to_addresses, date, snippet, is_read, is_starred, is_draft, has_attachments, raw_size)
                     VALUES (?1, 'acc1', 'fold1', ?2, ?3, 'Weekly Update', 'team@example.com', '[\"user@example.com\"]', '2026-01-01T00:00:00Z', 'Weekly', 0, 0, 0, 0, 128)",
                    rusqlite::params![
                        format!("bench-em-{i}"),
                        10_000 + i,
                        format!("<bench-{i}@example.com>")
                    ],
                )
                .unwrap();
            }
            tx.commit().unwrap();
        }

        let t_uncached = std::time::Instant::now();
        for i in 0..1000_i64 {
            let id = format!("bench-em-{i}");
            let _ = evaluate_rules_for_email_in_tx(&conn, "acc1", &id).unwrap();
        }
        let uncached_ms = t_uncached.elapsed().as_secs_f64() * 1000.0;

        let t_hoisted = std::time::Instant::now();
        let loaded = load_enabled_rules(&conn, "acc1").unwrap();
        let sample = EmailForRules {
            from_address: "team@example.com".to_string(),
            to_addresses: "[\"user@example.com\"]".to_string(),
            subject: "Weekly Update".to_string(),
            body_text: None,
            has_attachments: false,
        };
        for i in 0..1000_i64 {
            let id = format!("bench-em-{i}");
            let _ =
                evaluate_loaded_rules_for_email_in_tx(&conn, "acc1", &id, &loaded, Some(&sample))
                    .unwrap();
        }
        let hoisted_ms = t_hoisted.elapsed().as_secs_f64() * 1000.0;
        let speedup = uncached_ms / hoisted_ms.max(0.001);
        println!(
            "10WH_BENCH mail_rules_hoisted emails=1000 rules=25 uncached_ms={uncached_ms:.3} hoisted_ms={hoisted_ms:.3} speedup={speedup:.1}x"
        );
    }
}
