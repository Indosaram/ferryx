//! The change hooks: every place that stores a mail decision records it here. A call reads the
//! current row, so it is made after a change, and before a deletion (`deleted = true`).
//!
//! Entries name the account by address; the next sync turns them into records. Changes the
//! mail engine makes by itself (a snooze or reminder coming due, automatic sender approval) are
//! not recorded: every device reaches them on its own.

use rusqlite::{params, Connection, OptionalExtension};

use crate::error::Result;

pub const SNOOZE: &str = "snooze";
pub const REMINDER: &str = "reminder";
pub const MUTE: &str = "mute";
pub const SENDER: &str = "sender";
pub const RULE: &str = "rule";
pub const TEMPLATE: &str = "template";
pub const SIGNATURE: &str = "signature";
pub const ALERT: &str = "alert";

/// When the change happened. `Existing` records data that was there before this device joined
/// sync: it never replaces an entry, and loses to any later change on another device.
#[derive(Debug, Clone, Copy)]
pub enum Stamp {
    Now,
    Existing,
}

/// Inserts the rows of `select`, which yields (kind, account, item, value, updated_at). The
/// statement's `WHERE` clause is required by SQLite for an upsert from a `SELECT`.
fn record(
    conn: &Connection,
    stamp: Stamp,
    select: &str,
    params: &[&dyn rusqlite::ToSql],
) -> Result<()> {
    let conflict = match stamp {
        Stamp::Now => {
            "DO UPDATE SET value = excluded.value,
                 updated_at = MAX(excluded.updated_at, mail_sync_journal.updated_at + 1)"
        }
        Stamp::Existing => "DO NOTHING",
    };
    conn.execute(
        &format!(
            "INSERT INTO mail_sync_journal (kind, account, item, value, updated_at) {select}
             ON CONFLICT(kind, account, item) {conflict}"
        ),
        params,
    )?;
    super::wake().notify_one();
    Ok(())
}

/// SQL for the time of a change: now, or the row's own time (1 when it has none).
fn time(stamp: Stamp, column: &str) -> String {
    match stamp {
        Stamp::Now => "CAST((julianday('now') - 2440587.5) * 86400000 AS INTEGER)".to_string(),
        Stamp::Existing => {
            format!("COALESCE(CAST(strftime('%s', {column}) AS INTEGER) * 1000, 1)")
        }
    }
}

const MESSAGE_KEY: &str = "COALESCE(NULLIF(e.message_id, ''), e.remote_id)";

fn message_column(
    conn: &Connection,
    kind: &str,
    column: &str,
    email_id: &str,
    stamp: Stamp,
) -> Result<()> {
    // A snooze has no time of its own; an existing one yields to any change made elsewhere.
    let at = time(stamp, "NULL");
    record(
        conn,
        stamp,
        &format!(
            "SELECT ?1, lower(a.email), {MESSAGE_KEY},
                 CASE WHEN e.{column} IS NOT NULL THEN json_object('at', e.{column}) END, {at}
             FROM emails e JOIN accounts a ON a.id = e.account_id
             WHERE e.id = ?2 AND {MESSAGE_KEY} IS NOT NULL"
        ),
        &[&kind, &email_id],
    )
}

pub fn snooze(conn: &Connection, email_id: &str, stamp: Stamp) -> Result<()> {
    message_column(conn, SNOOZE, "snoozed_until", email_id, stamp)
}

pub fn reminder(conn: &Connection, email_id: &str, stamp: Stamp) -> Result<()> {
    message_column(conn, REMINDER, "reminder_at", email_id, stamp)
}

/// `thread_id` is the value `muted_threads` holds: the thread's Message-ID.
pub fn mute(conn: &Connection, account_id: &str, thread_id: &str, stamp: Stamp) -> Result<()> {
    let at = time(stamp, "m.created_at");
    record(
        conn,
        stamp,
        &format!(
            "SELECT 'mute', lower(a.email), ?2, CASE WHEN m.id IS NOT NULL THEN '{{}}' END, {at}
             FROM accounts a
             LEFT JOIN muted_threads m ON m.account_id = a.id AND m.thread_id = ?2
             WHERE a.id = ?1"
        ),
        &[&account_id, &thread_id],
    )
}

/// An approval or block the owner chose.
pub fn sender(conn: &Connection, account_id: &str, address: &str, stamp: Stamp) -> Result<()> {
    let at = time(stamp, "s.decided_at");
    record(
        conn,
        stamp,
        &format!(
            "SELECT 'sender', lower(a.email), s.sender_email,
                 json_object('status', s.status), {at}
             FROM sender_screening s JOIN accounts a ON a.id = s.account_id
             WHERE s.account_id = ?1 AND s.sender_email = ?2 AND s.status != 'pending'"
        ),
        &[&account_id, &address],
    )
}

pub fn rule(conn: &Connection, rule_id: &str, deleted: bool, stamp: Stamp) -> Result<()> {
    let at = time(stamp, "r.updated_at");
    record(
        conn,
        stamp,
        &format!(
            "SELECT 'rule', lower(a.email), r.id,
                 CASE WHEN ?2 THEN NULL ELSE json_object(
                     'name', r.name, 'priority', r.priority, 'isEnabled', r.is_enabled,
                     'conditions', r.conditions_json, 'actions', r.actions_json,
                     'stopProcessing', r.stop_processing, 'revision', r.revision) END, {at}
             FROM mail_rules r JOIN accounts a ON a.id = r.account_id
             WHERE r.id = ?1"
        ),
        &[&rule_id, &deleted],
    )
}

pub fn template(conn: &Connection, id: &str, deleted: bool, stamp: Stamp) -> Result<()> {
    let at = time(stamp, "t.updated_at");
    record(
        conn,
        stamp,
        &format!(
            "SELECT 'template', '', t.id,
                 CASE WHEN ?2 THEN NULL ELSE json_object('name', t.name, 'subject', t.subject,
                     'bodyHtml', t.body_html, 'bodyText', t.body_text) END, {at}
             FROM email_templates t WHERE t.id = ?1"
        ),
        &[&id, &deleted],
    )
}

/// A signature of one account, or of none (`account` empty).
pub fn signature(conn: &Connection, id: &str, deleted: bool, stamp: Stamp) -> Result<()> {
    let at = time(stamp, "s.updated_at");
    record(
        conn,
        stamp,
        &format!(
            "SELECT 'signature', COALESCE(lower(a.email), ''), s.id,
                 CASE WHEN ?2 THEN NULL ELSE json_object('name', s.name, 'bodyHtml', s.body_html,
                     'bodyText', s.body_text, 'isDefault', s.is_default) END, {at}
             FROM signatures s LEFT JOIN accounts a ON a.id = s.account_id WHERE s.id = ?1"
        ),
        &[&id, &deleted],
    )
}

/// The alert setting of one account ([`crate::alert_policy::AlertRule`]).
pub fn alert(conn: &Connection, account_id: &str, stamp: Stamp) -> Result<()> {
    let at = time(stamp, "s.updated_at");
    let key = crate::alert_policy::RULE_KEY;
    record(
        conn,
        stamp,
        &format!(
            "SELECT 'alert', lower(a.email), '', s.value, {at}
             FROM accounts a JOIN app_settings s ON s.key = ?2 || a.id
             WHERE a.id = ?1"
        ),
        &[&account_id, &key],
    )
}

/// The default signatures of `account_id` other than `keep`: they are about to stop being the
/// default, and are recorded again with [`signature`] after they did.
pub fn other_defaults(
    conn: &Connection,
    account_id: Option<&str>,
    keep: &str,
) -> Result<Vec<String>> {
    let mut statement = conn.prepare(
        "SELECT id FROM signatures WHERE account_id IS ?1 AND is_default != 0 AND id != ?2",
    )?;
    let ids = statement
        .query_map(params![account_id, keep], |row| row.get(0))?
        .collect::<rusqlite::Result<Vec<String>>>()?;
    Ok(ids)
}

/// Records the signature as deleted from the account it is about to leave.
pub fn signature_moving(conn: &Connection, id: &str, to: Option<&str>) -> Result<()> {
    let from: Option<Option<String>> = conn
        .query_row(
            "SELECT account_id FROM signatures WHERE id = ?1",
            [id],
            |row| row.get(0),
        )
        .optional()?;
    if from.is_some_and(|from| from.as_deref() != to) {
        signature(conn, id, true, Stamp::Now)?;
    }
    Ok(())
}

/// Records every decision already on this device, for its first sync.
pub(super) fn existing(conn: &Connection) -> Result<()> {
    let rows = |sql: &str| -> Result<Vec<(String, String)>> {
        let mut statement = conn.prepare(sql)?;
        let rows = statement
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    };
    for (id, _) in rows("SELECT id, id FROM emails WHERE snoozed_until IS NOT NULL")? {
        snooze(conn, &id, Stamp::Existing)?;
    }
    for (id, _) in rows("SELECT id, id FROM emails WHERE reminder_at IS NOT NULL")? {
        reminder(conn, &id, Stamp::Existing)?;
    }
    for (account, thread) in rows("SELECT account_id, thread_id FROM muted_threads")? {
        mute(conn, &account, &thread, Stamp::Existing)?;
    }
    // Stored approvals are mostly automatic; a block is always the owner's choice.
    for (account, address) in
        rows("SELECT account_id, sender_email FROM sender_screening WHERE status = 'blocked'")?
    {
        sender(conn, &account, &address, Stamp::Existing)?;
    }
    for (id, _) in rows("SELECT id, id FROM mail_rules")? {
        rule(conn, &id, false, Stamp::Existing)?;
    }
    for (id, _) in rows("SELECT id, id FROM email_templates")? {
        template(conn, &id, false, Stamp::Existing)?;
    }
    for (id, _) in rows("SELECT id, id FROM signatures")? {
        signature(conn, &id, false, Stamp::Existing)?;
    }
    for (id, _) in rows("SELECT id, id FROM accounts")? {
        alert(conn, &id, Stamp::Existing)?;
    }
    Ok(())
}
