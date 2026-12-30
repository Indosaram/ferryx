// Copyright 2026 Maho Browser. All rights reserved.

use chrono::{DateTime, Utc};
use rusqlite::OptionalExtension;
use serde_json::json;
use std::collections::VecDeque;
use std::ffi::c_void;
use std::os::raw::c_char;
use std::sync::{LazyLock, Mutex};

use crate::error::MailFfiError;
use crate::ffi::non_empty;
use crate::ffi::read_api::{accept_read, accept_read_call, blocking_json, MahoMailReadCallback};
use crate::otp::{best_otp_candidate, OtpMessage};
use crate::state::AppCtx;

#[cfg(test)]
#[path = "otp_api_tests.rs"]
mod tests;

/// Bounded deduplication ring of `(email_id, code)` pairs already broadcast as `OtpDetected`,
/// so subject arrival + body backfill never emit the same code twice.
static EMITTED_OTPS: LazyLock<Mutex<VecDeque<(String, String)>>> =
    LazyLock::new(|| Mutex::new(VecDeque::with_capacity(128)));

fn record_emitted_otp(email_id: &str, code: &str) -> bool {
    let mut ring = EMITTED_OTPS.lock().unwrap_or_else(|p| p.into_inner());
    if ring.iter().any(|(id, c)| id == email_id && c == code) {
        return false;
    }
    if ring.len() >= 128 {
        ring.pop_front();
    }
    ring.push_back((email_id.to_string(), code.to_string()));
    true
}

/// Inspects a freshly synced or backfilled inbox email for a one-time code and broadcasts
/// `MailEvent::OtpDetected` when found. Honors `mail.ai_excluded_accounts`, requires the message
/// to still be unread in an Inbox folder and within the OTP TTL, and deduplicates per
/// `(email_id, code)`.
pub(crate) fn maybe_emit_otp_for_email(ctx: &AppCtx, account_id: &str, email_id: &str) {
    let row = ctx.with_db(|conn| {
        if !crate::read::assistant_may_read_conn(conn, account_id).unwrap_or(false) {
            return Ok(None);
        }
        let fetched: Option<(String, String, Option<String>, Option<String>, String, String, Option<String>)> = conn
            .query_row(
                "SELECT e.subject, e.snippet, e.body_text, e.body_html, e.date, e.from_address, e.from_name
                 FROM emails e
                 JOIN folders f ON f.id = e.folder_id AND f.account_id = e.account_id
                 WHERE e.id = ?1
                   AND e.account_id = ?2
                   AND LOWER(f.folder_type) = 'inbox'
                   AND e.is_read = 0
                   AND e.is_draft = 0",
                rusqlite::params![email_id, account_id],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                        row.get(5)?,
                        row.get(6)?,
                    ))
                },
            )
            .optional()?;
        Ok(fetched)
    });

    let Ok(Some((subject, snippet, body_text, body_html, date_str, from_address, from_name))) = row
    else {
        return;
    };

    let now = Utc::now();
    let received_at = DateTime::parse_from_rfc3339(&date_str)
        .map(|dt| dt.with_timezone(&Utc))
        .or_else(|_| DateTime::parse_from_rfc2822(&date_str).map(|dt| dt.with_timezone(&Utc)))
        .or_else(|_| {
            chrono::NaiveDateTime::parse_from_str(&date_str, "%Y-%m-%d %H:%M:%S")
                .map(|naive| naive.and_utc())
        })
        .unwrap_or(now)
        .min(now);

    let effective_text = body_text
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(&snippet);
    let msg = OtpMessage {
        sender_email: Some(&from_address),
        recipient_email: None,
        page_origin: None,
        subject: &subject,
        body_text: effective_text,
        body_html: body_html.as_deref().unwrap_or(""),
        received_at,
        now,
    };

    if let Some(candidate) = best_otp_candidate(&msg) {
        if record_emitted_otp(email_id, &candidate.code) {
            let sender = from_name
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(&from_address);
            crate::ffi::emit_otp_detected_event(
                account_id,
                email_id,
                sender,
                &subject,
                &candidate.code,
                candidate.expires_at.timestamp_millis(),
            );
        }
    }
}

/// Longest look-back an OTP request may ask for. One-time codes live minutes;
/// a larger caller value is clamped to this so no caller can sweep old mail.
pub(crate) const MAX_OTP_AGE_SECONDS: i64 = 15 * 60;

/// Clamps a caller's look-back into `0..=MAX_OTP_AGE_SECONDS`; negative is invalid.
pub(crate) fn capped_otp_age(max_age_seconds: i64) -> Option<i64> {
    (max_age_seconds >= 0).then(|| max_age_seconds.min(MAX_OTP_AGE_SECONDS))
}

/// Builds the sargable OTP lookup SQL and bound parameters.
///
/// `date >= ?5` (with a 14-hour UTC-offset safety margin) plus `ORDER BY date DESC` allows SQLite
/// to range-scan `idx_emails_date` directly with no temp B-tree sort, while keeping
/// `julianday(date) >= julianday(?1)` for exact RFC3339 mixed-offset instant filtering.
pub(crate) fn build_otp_query(
    cutoff: DateTime<Utc>,
    account_filter: Option<&str>,
    folder_filter: Option<&str>,
    query_filter: Option<&str>,
) -> (String, Vec<rusqlite::types::Value>) {
    let cutoff_str = cutoff.to_rfc3339();
    // 14-hour lower margin with space separator (ASCII 0x20 < 'T' 0x54) covers every valid
    // RFC3339 timezone offset (UTC-12:00..UTC+14:00) and space-separated ISO-8601 timestamps.
    let cutoff_lower = (cutoff - chrono::Duration::hours(14))
        .format("%Y-%m-%d %H:%M:%S")
        .to_string();

    let excluded = crate::read::AI_EXCLUDED_KEY;
    let mut sql = format!(
        "SELECT subject, snippet, body_text, body_html, date, from_address
           FROM emails
          WHERE date >= ?5
            AND julianday(date) >= julianday(?1)
            AND account_id NOT IN (SELECT value FROM json_each(COALESCE(
                (SELECT value FROM app_settings WHERE key = '{excluded}'), '[]')))"
    );

    let mut params: Vec<rusqlite::types::Value> = vec![rusqlite::types::Value::Text(cutoff_str)];

    if let Some(acc) = account_filter {
        sql.push_str(" AND account_id = ?2");
        params.push(rusqlite::types::Value::Text(acc.to_string()));
    } else {
        sql.push_str(" AND (1=1 OR ?2 IS NULL)");
        params.push(rusqlite::types::Value::Null);
    }

    if let Some(fld) = folder_filter {
        sql.push_str(" AND folder_id = ?3");
        params.push(rusqlite::types::Value::Text(fld.to_string()));
    } else {
        sql.push_str(" AND (1=1 OR ?3 IS NULL)");
        params.push(rusqlite::types::Value::Null);
    }

    if let Some(q) = query_filter {
        sql.push_str(" AND (subject LIKE ?4 OR snippet LIKE ?4 OR body_text LIKE ?4)");
        params.push(rusqlite::types::Value::Text(format!("%{q}%")));
    } else {
        sql.push_str(" AND (1=1 OR ?4 IS NULL)");
        params.push(rusqlite::types::Value::Null);
    }

    params.push(rusqlite::types::Value::Text(cutoff_lower));
    sql.push_str(" ORDER BY date DESC LIMIT 20");
    (sql, params)
}

/// Extracts the best one-time code for the autofill of the page at
/// `page_origin`.
///
/// The origin is required: a code is only returned when its message is bound
/// to that origin (sender domain or a link to it), so a caller cannot harvest
/// arbitrary codes by leaving the origin out. `max_age_seconds` is clamped to
/// [`MAX_OTP_AGE_SECONDS`], and accounts the owner excluded from the assistant
/// (`mail.ai_excluded_accounts`) are never scanned. A missing origin or a
/// negative age rejects the call (no callback).
#[no_mangle]
pub extern "C" fn MahoMailExtractOtp(
    account_id: *const c_char,
    folder_id: *const c_char,
    query: *const c_char,
    max_age_seconds: i64,
    page_origin: *const c_char,
    callback: MahoMailReadCallback,
    user_data: *mut c_void,
) -> bool {
    accept_read_call(move || {
        // The requesting page must be known: without it domain binding cannot
        // run, so the call is refused instead of returning any code.
        if page_origin.is_null() {
            return false;
        }
        let Ok(origin) = non_empty(page_origin, "page_origin") else {
            return false;
        };
        let origin_filter = Some(origin);
        let Some(max_age_seconds) = capped_otp_age(max_age_seconds) else {
            return false;
        };
        let account_filter = if account_id.is_null() {
            None
        } else {
            non_empty(account_id, "account_id").ok()
        };
        let folder_filter = if folder_id.is_null() {
            None
        } else {
            non_empty(folder_id, "folder_id").ok()
        };
        let query_filter = if query.is_null() {
            None
        } else {
            non_empty(query, "query").ok()
        };

        accept_read(callback, user_data, move |ctx| {
            blocking_json(move || {
                let conn = ctx
                    .pool
                    .get()
                    .map_err(|e| MailFfiError::Pool(e.to_string()))?;

                // Fetch emails newer than max_age_seconds
                let cutoff = Utc::now() - chrono::Duration::seconds(max_age_seconds);
                let (sql, params) = build_otp_query(
                    cutoff,
                    account_filter.as_deref(),
                    folder_filter.as_deref(),
                    query_filter.as_deref(),
                );

                let mut stmt = conn.prepare(&sql).map_err(|e| {
                    MailFfiError::Core(ferryx_mail_core::error::AppError::Database(e))
                })?;

                let rows = stmt
                    .query_map(rusqlite::params_from_iter(params), |row| {
                        let subject: String = row.get(0)?;
                        let snippet: String = row.get(1)?;
                        let body_text: Option<String> = row.get(2)?;
                        let body_html: Option<String> = row.get(3)?;
                        let date_str: String = row.get(4)?;
                        let from_address: Option<String> = row.get(5)?;
                        Ok((
                            subject,
                            snippet,
                            body_text,
                            body_html,
                            date_str,
                            from_address,
                        ))
                    })
                    .map_err(|e| {
                        MailFfiError::Core(ferryx_mail_core::error::AppError::Database(e))
                    })?;

                let mut best_candidate = None;

                for (subject, snippet, body_text, body_html, date_str, from_address) in
                    rows.flatten()
                {
                    // A future Date header is clamped to now, so it cannot look fresher
                    // than mail that really just arrived.
                    let parsed_date = DateTime::parse_from_rfc3339(&date_str)
                        .map(|dt| dt.with_timezone(&Utc))
                        .unwrap_or(cutoff)
                        .min(Utc::now());

                    let body_t = body_text.unwrap_or(snippet);
                    let body_h = body_html.unwrap_or_default();

                    let msg = OtpMessage {
                        sender_email: from_address.as_deref(),
                        recipient_email: None,
                        page_origin: origin_filter.as_deref(),
                        subject: &subject,
                        body_text: &body_t,
                        body_html: &body_h,
                        received_at: parsed_date,
                        now: Utc::now(),
                    };

                    if let Some(cand) = best_otp_candidate(&msg) {
                        match best_candidate {
                            None => best_candidate = Some(cand),
                            Some(ref current) if cand.confidence > current.confidence => {
                                best_candidate = Some(cand);
                            }
                            _ => {}
                        }
                    }
                }

                if let Some(cand) = best_candidate {
                    let mappings = json!([
                        {"field": "otp", "name": "one-time-code", "value": cand.code},
                        {"field": "code", "name": "one-time-code", "value": cand.code}
                    ]);
                    Ok(mappings)
                } else {
                    Ok(json!([]))
                }
            })
        })
    })
}
