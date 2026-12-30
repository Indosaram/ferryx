use super::email::{collapse_folder_copies, email_date_instant, row_to_email_summary};
use crate::error::AppError;
use crate::models::search::{SearchQuery, SearchResult};
use rusqlite::types::Value;

#[allow(dead_code)]
fn has_search_operators(input: &str) -> bool {
    let operators = [
        "from:", "to:", "has:", "is:", "before:", "after:", "subject:", "in:",
    ];
    operators.iter().any(|op| input.contains(op))
}

/// Parse Gmail-style search operators (from:, to:, has:, is:, before:, after:, subject:, in:)
/// from a raw query string. Quoted values supported. Remaining text goes to FTS `query` field.
pub fn parse_search_query(input: &str) -> SearchQuery {
    let mut query = SearchQuery::default();
    let mut fts_parts: Vec<String> = Vec::new();

    let tokens = tokenize_query(input);

    for token in tokens {
        if let Some(value) = token.strip_prefix("from:") {
            let v = unquote(value);
            if !v.is_empty() {
                query.from = Some(v);
            }
        } else if let Some(value) = token.strip_prefix("to:") {
            let v = unquote(value);
            if !v.is_empty() {
                query.to = Some(v);
            }
        } else if let Some(value) = token.strip_prefix("has:") {
            let v = unquote(value).to_lowercase();
            if v == "attachment" || v == "attachments" {
                query.has_attachment = Some(true);
            }
        } else if let Some(value) = token.strip_prefix("is:") {
            let v = unquote(value).to_lowercase();
            match v.as_str() {
                "unread" => query.is_unread = Some(true),
                "starred" => query.is_starred = Some(true),
                "read" => query.is_unread = Some(false),
                _ => {}
            }
        } else if let Some(value) = token.strip_prefix("before:") {
            let v = unquote(value);
            if !v.is_empty() {
                query.date_to = Some(v);
            }
        } else if let Some(value) = token.strip_prefix("after:") {
            let v = unquote(value);
            if !v.is_empty() {
                query.date_from = Some(v);
            }
        } else if let Some(value) = token.strip_prefix("subject:") {
            let v = unquote(value);
            if !v.is_empty() {
                query.subject = Some(v);
            }
        } else if let Some(value) = token.strip_prefix("in:") {
            let v = unquote(value);
            if !v.is_empty() {
                query.mailbox = Some(v);
            }
        } else {
            let t = token.trim().to_string();
            if !t.is_empty() {
                fts_parts.push(t);
            }
        }
    }

    query.query = fts_parts.join(" ");
    query
}

/// Split input into operator:value tokens while respecting quoted strings.
fn tokenize_query(input: &str) -> Vec<String> {
    let mut tokens: Vec<String> = Vec::new();
    let mut current = String::new();
    let chars = input.chars();
    let mut in_quote = false;

    for ch in chars {
        if ch == '"' {
            in_quote = !in_quote;
            current.push(ch);
        } else if ch == ' ' && !in_quote {
            let trimmed = current.trim().to_string();
            if !trimmed.is_empty() {
                tokens.push(trimmed);
            }
            current.clear();
        } else {
            current.push(ch);
        }
    }

    let trimmed = current.trim().to_string();
    if !trimmed.is_empty() {
        tokens.push(trimmed);
    }

    tokens
}

/// Strip surrounding quotes from a value.
fn unquote(value: &str) -> String {
    let v = value.trim();
    if v.len() >= 2 && v.starts_with('"') && v.ends_with('"') {
        v[1..v.len() - 1].to_string()
    } else {
        v.to_string()
    }
}

fn sanitize_fts_query(input: &str) -> String {
    input
        .split_whitespace()
        .filter(|t| !t.is_empty())
        .map(|token| {
            let escaped = token.replace('"', "\"\"");
            format!("\"{escaped}\"")
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Build an FTS5 column prefix prefilter for `from:` / `subject:` while keeping
/// `LIKE '%...%'` as the exact substring post-filter. Returns `None` for values
/// with SQL `LIKE` wildcards or fewer than 2 alphanumeric characters.
fn build_fts_column_prefilter(column: &str, value: &str) -> Option<String> {
    let trimmed = value.trim();
    if trimmed.contains('%') || trimmed.contains('_') {
        return None;
    }
    let alnum_count = trimmed.chars().filter(|c| c.is_alphanumeric()).count();
    if alnum_count < 2 {
        return None;
    }
    let escaped = trimmed.replace('"', "\"\"");
    Some(format!("{column}:\"{escaped}\"*"))
}

/// O(log N) index check on `idx_emails_date` for legacy RFC2822 or non-ISO date strings.
/// Canonical UTC RFC3339 timestamps start with `'0'..'9'`; RFC2822 weekdays (`Mon,`..`Sun,`)
/// start with ASCII letters (`>= ':'`).
fn has_non_iso_dates(conn: &rusqlite::Connection) -> Result<bool, AppError> {
    let has_legacy: i64 = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM emails WHERE date >= ':')
             OR EXISTS(SELECT 1 FROM emails WHERE date < '0')",
        [],
        |row| row.get(0),
    )?;
    Ok(has_legacy != 0)
}

fn count_matching_rows(
    conn: &rusqlite::Connection,
    from_clause: &str,
    where_sql: &str,
    params: &[Value],
) -> Result<i64, AppError> {
    let sql = format!("SELECT COUNT(*) FROM {from_clause} {where_sql}");
    let count: i64 = conn.query_row(&sql, rusqlite::params_from_iter(params.iter()), |row| {
        row.get(0)
    })?;
    Ok(count)
}

fn count_distinct_messages(
    conn: &rusqlite::Connection,
    from_clause: &str,
    where_sql: &str,
    params: &[Value],
) -> Result<i64, AppError> {
    let sql = format!(
        "SELECT COUNT(DISTINCT CASE
             WHEN e.message_id IS NULL OR e.message_id = '' THEN 'id:' || e.id
             ELSE e.account_id || char(0) || e.message_id
         END)
         FROM {from_clause} {where_sql}"
    );
    let count: i64 = conn.query_row(&sql, rusqlite::params_from_iter(params.iter()), |row| {
        row.get(0)
    })?;
    Ok(count)
}

const SEARCH_SELECT_COLUMNS: &str =
    "e.id, e.account_id, e.folder_id, e.uid, e.message_id, e.subject, e.from_address,
                e.from_name, e.date, e.snippet, e.is_read, e.is_starred,
                e.is_draft, e.has_attachments, e.smart_category, e.is_pinned,
                e.snoozed_until, e.reminder_at";

pub fn search_emails(
    conn: &rusqlite::Connection,
    query: &SearchQuery,
) -> Result<SearchResult, AppError> {
    let has_fts = !query.query.trim().is_empty();
    let has_filters = query.from.is_some()
        || query.to.is_some()
        || query.subject.is_some()
        || query.has_attachment.is_some()
        || query.is_unread.is_some()
        || query.is_starred.is_some()
        || query.account_id.is_some()
        || query.folder_id.is_some()
        || query.mailbox.is_some()
        || query.date_from.is_some()
        || query.date_to.is_some();

    if !has_fts && !has_filters {
        return Ok(SearchResult {
            emails: Vec::new(),
            total_count: 0,
            query: query.query.clone(),
        });
    }

    let limit = query.limit.unwrap_or(50);
    let offset = query.offset.unwrap_or(0);

    let mut params: Vec<Value> = Vec::new();
    let mut where_clauses = vec![
        "(e.snoozed_until IS NULL OR julianday(e.snoozed_until) <= julianday('now'))".to_string(),
    ];

    let mut fts_clauses: Vec<String> = Vec::new();
    if has_fts {
        let sanitized = sanitize_fts_query(query.query.trim());
        if !sanitized.is_empty() {
            fts_clauses.push(sanitized);
        }
    }
    if let Some(ref from) = query.from {
        if let Some(clause) = build_fts_column_prefilter("from_address", from) {
            fts_clauses.push(clause);
        }
    }
    if let Some(ref subject) = query.subject {
        if let Some(clause) = build_fts_column_prefilter("subject", subject) {
            fts_clauses.push(clause);
        }
    }

    // Drive from `emails_fts` first via `CROSS JOIN` when FTS5 is active so SQLite
    // never scans an `account_id` index on `emails` and probes FTS5 row-by-row.
    let from_clause = if !fts_clauses.is_empty() {
        params.push(Value::Text(fts_clauses.join(" ")));
        where_clauses.push(format!("emails_fts MATCH ?{}", params.len()));
        "emails_fts fts CROSS JOIN emails e ON e.rowid = fts.rowid"
    } else {
        "emails e"
    };

    if let Some(ref account_id) = query.account_id {
        params.push(Value::Text(account_id.clone()));
        where_clauses.push(format!("e.account_id = ?{}", params.len()));
    }
    if let Some(ref folder_id) = query.folder_id {
        params.push(Value::Text(folder_id.clone()));
        where_clauses.push(format!("e.folder_id = ?{}", params.len()));
    }
    if let Some(ref mailbox) = query.mailbox {
        params.push(Value::Text(mailbox.clone()));
        let idx = params.len();
        where_clauses.push(format!(
            "EXISTS (SELECT 1 FROM folders f WHERE f.id = e.folder_id
             AND f.account_id = e.account_id
             AND (f.name = ?{idx} COLLATE NOCASE OR f.path = ?{idx} COLLATE NOCASE
                  OR f.folder_type = ?{idx} COLLATE NOCASE))"
        ));
    }
    if let Some(ref from) = query.from {
        params.push(Value::Text(format!("%{from}%")));
        where_clauses.push(format!("e.from_address LIKE ?{}", params.len()));
    }
    if let Some(ref to) = query.to {
        params.push(Value::Text(format!("%{to}%")));
        where_clauses.push(format!("e.to_addresses LIKE ?{}", params.len()));
    }
    if let Some(ref subject) = query.subject {
        params.push(Value::Text(format!("%{subject}%")));
        where_clauses.push(format!("e.subject LIKE ?{}", params.len()));
    }
    for (column, value) in [
        ("e.has_attachments", query.has_attachment),
        ("e.is_read", query.is_unread.map(|unread| !unread)),
        ("e.is_starred", query.is_starred),
    ] {
        if let Some(value) = value {
            params.push(Value::Integer(i64::from(value)));
            where_clauses.push(format!("{column} = ?{}", params.len()));
        }
    }
    let date_from = query
        .date_from
        .as_deref()
        .map(parse_date_bound)
        .transpose()?;
    let date_to = query.date_to.as_deref().map(parse_date_bound).transpose()?;
    // Preserve inclusive calendar-day date_to while comparing timezone-aware instants.
    let date_to_exclusive = query
        .date_to
        .as_deref()
        .filter(|value| chrono::NaiveDate::parse_from_str(value, "%Y-%m-%d").is_ok())
        .and(date_to)
        .and_then(|date| date.checked_add_signed(chrono::Duration::days(1)));

    // Fast SQL-pushed ORDER BY + LIMIT/OFFSET path when all stored dates are canonical ISO/UTC.
    if limit >= 0 && !has_non_iso_dates(conn)? {
        if let Some(from) = date_from {
            params.push(Value::Text(
                from.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
            ));
            where_clauses.push(format!("e.date >= ?{}", params.len()));
        }
        match (date_to_exclusive, date_to) {
            (Some(end), _) => {
                params.push(Value::Text(
                    end.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
                ));
                where_clauses.push(format!("e.date < ?{}", params.len()));
            }
            (_, Some(end)) => {
                params.push(Value::Text(
                    end.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
                ));
                where_clauses.push(format!("e.date <= ?{}", params.len()));
            }
            _ => {}
        }

        let where_sql = format!("WHERE {}", where_clauses.join(" AND "));
        let offset_clamped = offset.max(0);

        if query.folder_id.is_some() {
            let total_count = count_matching_rows(conn, from_clause, &where_sql, &params)?;
            let mut page_params = params;
            page_params.push(Value::Integer(limit));
            let limit_idx = page_params.len();
            page_params.push(Value::Integer(offset_clamped));
            let offset_idx = page_params.len();
            let select_sql = format!(
                "SELECT {SEARCH_SELECT_COLUMNS}
                 FROM {from_clause} {where_sql}
                 ORDER BY e.date DESC, e.id ASC
                 LIMIT ?{limit_idx} OFFSET ?{offset_idx}",
            );
            let mut stmt = conn.prepare(&select_sql)?;
            let emails = stmt
                .query_map(
                    rusqlite::params_from_iter(page_params.iter()),
                    row_to_email_summary,
                )?
                .collect::<Result<Vec<_>, _>>()?;
            return Ok(SearchResult {
                emails,
                total_count,
                query: query.query.clone(),
            });
        }

        let offset_usize = offset_clamped as usize;
        let limit_usize = limit as usize;
        let needed = offset_usize.saturating_add(limit_usize);
        let mut fetch_limit = (needed.saturating_mul(2).saturating_add(16).max(64)) as i64;
        loop {
            let mut page_params = params.clone();
            page_params.push(Value::Integer(fetch_limit));
            let limit_idx = page_params.len();
            let select_sql = format!(
                "SELECT {SEARCH_SELECT_COLUMNS}
                 FROM {from_clause} {where_sql}
                 ORDER BY e.date DESC, e.id ASC
                 LIMIT ?{limit_idx}",
            );
            let mut stmt = conn.prepare(&select_sql)?;
            let raw_emails = stmt
                .query_map(
                    rusqlite::params_from_iter(page_params.iter()),
                    row_to_email_summary,
                )?
                .collect::<Result<Vec<_>, _>>()?;
            let raw_len = raw_emails.len();
            let collapsed = collapse_folder_copies(conn, raw_emails)?;
            let exhausted = (raw_len as i64) < fetch_limit;
            if exhausted || collapsed.len() >= needed {
                let total_count = if exhausted {
                    collapsed.len() as i64
                } else if collapsed.len() == raw_len {
                    count_matching_rows(conn, from_clause, &where_sql, &params)?
                } else {
                    count_distinct_messages(conn, from_clause, &where_sql, &params)?
                };
                let emails = collapsed
                    .into_iter()
                    .skip(offset_usize)
                    .take(limit_usize)
                    .collect();
                return Ok(SearchResult {
                    emails,
                    total_count,
                    query: query.query.clone(),
                });
            }
            fetch_limit = fetch_limit.saturating_mul(2);
        }
    }

    let where_sql = if where_clauses.is_empty() {
        "WHERE 1=1".to_string()
    } else {
        format!("WHERE {}", where_clauses.join(" AND "))
    };

    let select_sql = format!(
        "SELECT {SEARCH_SELECT_COLUMNS}
         FROM {from_clause} {where_sql}",
    );

    let mut stmt = conn.prepare(&select_sql)?;
    let mut emails = stmt
        .query_map(
            rusqlite::params_from_iter(params.iter()),
            row_to_email_summary,
        )?
        .collect::<Result<Vec<_>, _>>()?;
    // Legacy RFC2822 values cannot be compared by SQLite's text/date functions.
    // Filter and order candidates as instants before counting or slicing the page.
    emails.retain(|email| {
        if date_from.is_none() && date_to.is_none() {
            return true;
        }
        let Some(date) = email_date_instant(&email.date) else {
            return false;
        };
        date_from.is_none_or(|from| date >= from)
            && match (date_to_exclusive, date_to) {
                (Some(end), _) => date < end,
                (_, Some(end)) => date <= end,
                _ => true,
            }
    });
    emails.sort_by_cached_key(|email| {
        (
            std::cmp::Reverse(email_date_instant(&email.date)),
            email.id.clone(),
        )
    });
    let emails = if query.folder_id.is_none() {
        collapse_folder_copies(conn, emails)?
    } else {
        emails
    };
    let total_count = emails.len() as i64;
    let emails = emails
        .into_iter()
        .skip(offset.max(0) as usize)
        .take(if limit < 0 {
            usize::MAX
        } else {
            limit as usize
        })
        .collect();

    Ok(SearchResult {
        emails,
        total_count,
        query: query.query.clone(),
    })
}

fn parse_date_bound(value: &str) -> Result<chrono::DateTime<chrono::Utc>, AppError> {
    email_date_instant(value)
        .ok_or_else(|| AppError::Validation(format!("Invalid search date: {value}")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_helpers::{seed_test_data, setup_test_db};

    #[test]
    fn test_search_empty_query() {
        let conn = setup_test_db();
        seed_test_data(&conn);
        let query = SearchQuery {
            query: "".to_string(),
            account_id: None,
            folder_id: None,
            limit: None,
            offset: None,
            from: None,
            to: None,
            subject: None,
            has_attachment: None,
            is_unread: None,
            is_starred: None,
            date_from: None,
            date_to: None,
            ..Default::default()
        };
        let result = search_emails(&conn, &query).unwrap();
        assert_eq!(result.emails.len(), 0);
        assert_eq!(result.total_count, 0);
    }

    #[test]
    fn test_search_by_subject() {
        let conn = setup_test_db();
        seed_test_data(&conn);
        let query = SearchQuery {
            query: "Hello".to_string(),
            account_id: None,
            folder_id: None,
            limit: None,
            offset: None,
            from: None,
            to: None,
            subject: None,
            has_attachment: None,
            is_unread: None,
            is_starred: None,
            date_from: None,
            date_to: None,
            ..Default::default()
        };
        let result = search_emails(&conn, &query).unwrap();
        assert_eq!(result.emails.len(), 2);
    }

    #[test]
    fn test_search_by_body() {
        let conn = setup_test_db();
        seed_test_data(&conn);
        let query = SearchQuery {
            query: "reply".to_string(),
            account_id: None,
            folder_id: None,
            limit: None,
            offset: None,
            from: None,
            to: None,
            subject: None,
            has_attachment: None,
            is_unread: None,
            is_starred: None,
            date_from: None,
            date_to: None,
            ..Default::default()
        };
        let result = search_emails(&conn, &query).unwrap();
        assert_eq!(result.emails.len(), 1);
        assert_eq!(result.emails[0].id, "em2");
    }

    #[test]
    fn test_search_with_account_filter() {
        let conn = setup_test_db();
        seed_test_data(&conn);
        let query = SearchQuery {
            query: "Hello".to_string(),
            account_id: Some("acc1".to_string()),
            folder_id: None,
            limit: None,
            offset: None,
            from: None,
            to: None,
            subject: None,
            has_attachment: None,
            is_unread: None,
            is_starred: None,
            date_from: None,
            date_to: None,
            ..Default::default()
        };
        let result = search_emails(&conn, &query).unwrap();
        assert_eq!(result.emails.len(), 2);
    }

    #[test]
    fn test_search_with_limit() {
        let conn = setup_test_db();
        seed_test_data(&conn);
        let query = SearchQuery {
            query: "test".to_string(),
            account_id: None,
            folder_id: None,
            limit: Some(1),
            offset: None,
            from: None,
            to: None,
            subject: None,
            has_attachment: None,
            is_unread: None,
            is_starred: None,
            date_from: None,
            date_to: None,
            ..Default::default()
        };
        let result = search_emails(&conn, &query).unwrap();
        assert_eq!(result.emails.len(), 1);
    }

    #[test]
    fn test_search_without_folder_collapses_gmail_label_copies() {
        let conn = setup_test_db();
        seed_test_data(&conn);
        conn.execute(
            "INSERT INTO folders (id, account_id, name, path, folder_type) VALUES ('allmail', 'acc1', 'All Mail', '[Gmail]/All Mail', 'archive')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO emails (id, account_id, folder_id, uid, message_id, subject, from_address, date, snippet, is_read, is_starred, is_draft, has_attachments)
             SELECT 'em1-allmail', account_id, 'allmail', 901, message_id, subject, from_address, date, snippet, is_read, is_starred, is_draft, has_attachments FROM emails WHERE id = 'em1'",
            [],
        )
        .unwrap();
        let query = SearchQuery {
            query: "".to_string(),
            account_id: Some("acc1".to_string()),
            is_unread: Some(true),
            ..Default::default()
        };

        let result = search_emails(&conn, &query).unwrap();

        let ids: Vec<&str> = result
            .emails
            .iter()
            .map(|email| email.id.as_str())
            .collect();
        assert_eq!(ids, vec!["em1"]);
        assert_eq!(result.total_count, 1);
    }

    #[test]
    fn test_search_empty_query_and_no_filters() {
        let conn = setup_test_db();
        seed_test_data(&conn);
        let query = SearchQuery {
            query: "".to_string(),
            account_id: None,
            folder_id: None,
            limit: None,
            offset: None,
            from: None,
            to: None,
            subject: None,
            has_attachment: None,
            is_unread: None,
            is_starred: None,
            date_from: None,
            date_to: None,
            ..Default::default()
        };
        let result = search_emails(&conn, &query).unwrap();
        assert_eq!(result.emails.len(), 0);
        assert_eq!(result.total_count, 0);
    }

    #[test]
    fn test_fts_only() {
        let conn = setup_test_db();
        seed_test_data(&conn);
        let query = SearchQuery {
            query: "Hello".to_string(),
            account_id: None,
            folder_id: None,
            limit: None,
            offset: None,
            from: None,
            to: None,
            subject: None,
            has_attachment: None,
            is_unread: None,
            is_starred: None,
            date_from: None,
            date_to: None,
            ..Default::default()
        };
        let result = search_emails(&conn, &query).unwrap();
        assert_eq!(result.emails.len(), 2);
    }

    #[test]
    fn test_filters_only_no_fts() {
        let conn = setup_test_db();
        seed_test_data(&conn);
        let query = SearchQuery {
            query: "".to_string(),
            account_id: None,
            folder_id: None,
            limit: None,
            offset: None,
            from: Some("sender".to_string()),
            to: None,
            subject: None,
            has_attachment: None,
            is_unread: None,
            is_starred: None,
            date_from: None,
            date_to: None,
            ..Default::default()
        };
        let result = search_emails(&conn, &query).unwrap();
        assert_eq!(result.emails.len(), 1);
        assert_eq!(result.emails[0].id, "em1");
    }

    #[test]
    fn test_fts_plus_filters() {
        let conn = setup_test_db();
        seed_test_data(&conn);
        let query = SearchQuery {
            query: "Hello".to_string(),
            account_id: None,
            folder_id: None,
            limit: None,
            offset: None,
            from: None,
            to: None,
            subject: None,
            has_attachment: None,
            is_unread: None,
            is_starred: Some(true),
            date_from: None,
            date_to: None,
            ..Default::default()
        };
        let result = search_emails(&conn, &query).unwrap();
        assert_eq!(result.emails.len(), 1);
        assert_eq!(result.emails[0].id, "em2");
    }

    #[test]
    fn test_from_filter() {
        let conn = setup_test_db();
        seed_test_data(&conn);
        let query = SearchQuery {
            query: "".to_string(),
            account_id: None,
            folder_id: None,
            limit: None,
            offset: None,
            from: Some("user@example.com".to_string()),
            to: None,
            subject: None,
            has_attachment: None,
            is_unread: None,
            is_starred: None,
            date_from: None,
            date_to: None,
            ..Default::default()
        };
        let result = search_emails(&conn, &query).unwrap();
        assert_eq!(result.emails.len(), 2);
    }

    #[test]
    fn test_to_filter() {
        let conn = setup_test_db();
        seed_test_data(&conn);
        let query = SearchQuery {
            query: "".to_string(),
            account_id: None,
            folder_id: None,
            limit: None,
            offset: None,
            from: None,
            to: Some("sender".to_string()),
            subject: None,
            has_attachment: None,
            is_unread: None,
            is_starred: None,
            date_from: None,
            date_to: None,
            ..Default::default()
        };
        let result = search_emails(&conn, &query).unwrap();
        assert_eq!(result.emails.len(), 1);
        assert_eq!(result.emails[0].id, "em2");
    }

    #[test]
    fn test_date_range() {
        let conn = setup_test_db();
        seed_test_data(&conn);
        let query = SearchQuery {
            query: "".to_string(),
            account_id: None,
            folder_id: None,
            limit: None,
            offset: None,
            from: None,
            to: None,
            subject: None,
            has_attachment: None,
            is_unread: None,
            is_starred: None,
            date_from: Some("2024-01-16".to_string()),
            date_to: None,
            ..Default::default()
        };
        let result = search_emails(&conn, &query).unwrap();
        assert_eq!(result.emails.len(), 1);
        assert_eq!(result.emails[0].id, "em3");
    }

    #[test]
    fn test_special_chars_in_query() {
        let conn = setup_test_db();
        seed_test_data(&conn);
        let query = SearchQuery {
            query: "hello \"world".to_string(),
            account_id: None,
            folder_id: None,
            limit: None,
            offset: None,
            from: None,
            to: None,
            subject: None,
            has_attachment: None,
            is_unread: None,
            is_starred: None,
            date_from: None,
            date_to: None,
            ..Default::default()
        };
        let result = search_emails(&conn, &query);
        assert!(result.is_ok());
    }

    #[test]
    fn test_fts_column_prefix_injection() {
        let conn = setup_test_db();
        seed_test_data(&conn);
        let query = SearchQuery {
            query: "subject:hack".to_string(),
            account_id: None,
            folder_id: None,
            limit: None,
            offset: None,
            from: None,
            to: None,
            subject: None,
            has_attachment: None,
            is_unread: None,
            is_starred: None,
            date_from: None,
            date_to: None,
            ..Default::default()
        };
        let result = search_emails(&conn, &query);
        assert!(result.is_ok());
    }

    #[test]
    fn test_quotes_in_query() {
        let conn = setup_test_db();
        seed_test_data(&conn);
        let query = SearchQuery {
            query: "\"test\"".to_string(),
            account_id: None,
            folder_id: None,
            limit: None,
            offset: None,
            from: None,
            to: None,
            subject: None,
            has_attachment: None,
            is_unread: None,
            is_starred: None,
            date_from: None,
            date_to: None,
            ..Default::default()
        };
        let result = search_emails(&conn, &query);
        assert!(result.is_ok());
    }

    #[test]
    fn test_pagination() {
        let conn = setup_test_db();
        seed_test_data(&conn);
        let query_page1 = SearchQuery {
            query: "Hello".to_string(),
            account_id: None,
            folder_id: None,
            limit: Some(1),
            offset: Some(0),
            from: None,
            to: None,
            subject: None,
            has_attachment: None,
            is_unread: None,
            is_starred: None,
            date_from: None,
            date_to: None,
            ..Default::default()
        };
        let result1 = search_emails(&conn, &query_page1).unwrap();
        assert_eq!(result1.emails.len(), 1);
        assert_eq!(result1.total_count, 2);

        let query_page2 = SearchQuery {
            query: "Hello".to_string(),
            account_id: None,
            folder_id: None,
            limit: Some(1),
            offset: Some(1),
            from: None,
            to: None,
            subject: None,
            has_attachment: None,
            is_unread: None,
            is_starred: None,
            date_from: None,
            date_to: None,
            ..Default::default()
        };
        let result2 = search_emails(&conn, &query_page2).unwrap();
        assert_eq!(result2.emails.len(), 1);
        assert_eq!(result2.total_count, 2);
        assert_ne!(result1.emails[0].id, result2.emails[0].id);
    }

    #[test]
    fn test_fast_path_pagination_and_collapse_folder_copies_with_duplicates() {
        let conn = setup_test_db();
        seed_test_data(&conn);
        conn.execute(
            "INSERT INTO folders (id, account_id, name, path, folder_type)
             VALUES ('allmail', 'acc1', 'All Mail', '[Gmail]/All Mail', 'archive')",
            [],
        )
        .unwrap();
        // Insert 120 unique unread emails in INBOX AND duplicate copies in [Gmail]/All Mail
        // so both overscan expansion and COUNT(DISTINCT ...) are exercised.
        let tx = conn.unchecked_transaction().unwrap();
        {
            let mut stmt = tx
                .prepare(
                    "INSERT INTO emails (id, account_id, folder_id, uid, message_id, subject, from_address, date, is_read)
                     VALUES (?1, 'acc1', ?2, ?3, ?4, ?5, ?6, ?7, 0)",
                )
                .unwrap();
            for i in 1..=120_i64 {
                let hour = (i / 60) % 24;
                let min = i % 60;
                let date = format!("2025-03-01T{hour:02}:{min:02}:00Z");
                let msg_id = format!("<dup-{i}@example.com>");
                let from = format!("newsletter-{i}@ex.org");
                stmt.execute(rusqlite::params![
                    format!("inb-{i}"),
                    "fold1",
                    100 + i,
                    &msg_id,
                    format!("Digest #{i}"),
                    &from,
                    &date,
                ])
                .unwrap();
                stmt.execute(rusqlite::params![
                    format!("all-{i}"),
                    "allmail",
                    1000 + i,
                    &msg_id,
                    format!("Digest #{i}"),
                    &from,
                    &date,
                ])
                .unwrap();
            }
        }
        tx.commit().unwrap();

        // Cross-folder search: 120 new unread + 1 seeded unread (em1) = 121 unique unread messages.
        let page1 = search_emails(
            &conn,
            &SearchQuery {
                account_id: Some("acc1".into()),
                is_unread: Some(true),
                limit: Some(10),
                offset: Some(0),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(page1.total_count, 121);
        assert_eq!(page1.emails.len(), 10);
        // Every collapsed row must prefer the INBOX copy over [Gmail]/All Mail.
        assert!(page1.emails.iter().all(|e| e.folder_id == "fold1"));
        assert_eq!(page1.emails[0].id, "inb-120");
        assert_eq!(page1.emails[9].id, "inb-111");

        let page2 = search_emails(
            &conn,
            &SearchQuery {
                account_id: Some("acc1".into()),
                is_unread: Some(true),
                limit: Some(10),
                offset: Some(10),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(page2.total_count, 121);
        assert_eq!(page2.emails.len(), 10);
        assert_eq!(page2.emails[0].id, "inb-110");

        // Folder-scoped search skips collapsing and uses direct SQL LIMIT/OFFSET.
        let scoped = search_emails(
            &conn,
            &SearchQuery {
                account_id: Some("acc1".into()),
                folder_id: Some("allmail".into()),
                is_unread: Some(true),
                limit: Some(5),
                offset: Some(0),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(scoped.total_count, 120);
        assert_eq!(scoped.emails.len(), 5);
        assert_eq!(scoped.emails[0].id, "all-120");

        // FTS5 from: prefilter + LIKE post-filter exact substring parity:
        // "newsletter-10" matches newsletter-10 and newsletter-100..109 (11 unique messages).
        let from_res = search_emails(
            &conn,
            &SearchQuery {
                account_id: Some("acc1".into()),
                from: Some("newsletter-10".into()),
                limit: Some(50),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(from_res.total_count, 11);
        assert_eq!(from_res.emails.len(), 11);
        assert!(from_res
            .emails
            .iter()
            .all(|e| e.from_address.contains("newsletter-10")));

        // Short (<2 alnum) from: query skips FTS5 prefilter and still works via LIKE.
        let short_from = search_emails(
            &conn,
            &SearchQuery {
                account_id: Some("acc1".into()),
                from: Some("s".into()),
                limit: Some(5),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(!short_from.emails.is_empty());
    }

    #[test]
    #[ignore = "10WH benchmark"]
    fn bench_10wh_search_unread_and_from_100k() {
        let conn = setup_test_db();
        seed_test_data(&conn);
        let tx = conn.unchecked_transaction().unwrap();
        {
            let mut stmt = tx
                .prepare(
                    "INSERT INTO emails (id, account_id, folder_id, uid, message_id, subject, from_address, date, is_read)
                     VALUES (?1, 'acc1', 'fold1', ?2, ?3, ?4, ?5, ?6, ?7)",
                )
                .unwrap();
            for i in 10..=100_009_i64 {
                let day = (i % 28) + 1;
                let sec = i % 60;
                stmt.execute(rusqlite::params![
                    format!("s-bench-{i}"),
                    i,
                    format!("<s-bench-{i}@ex.org>"),
                    if i % 10 == 0 {
                        format!("Re: Invoice #{i}")
                    } else {
                        format!("Weekly update #{i}")
                    },
                    format!("newsletter-{}@ex.org", i % 2000),
                    format!("2025-01-{day:02}T12:00:{sec:02}Z"),
                    if i % 5 == 0 { 0 } else { 1 },
                ])
                .unwrap();
            }
        }
        tx.commit().unwrap();

        let t0 = std::time::Instant::now();
        let r1 = search_emails(
            &conn,
            &SearchQuery {
                account_id: Some("acc1".into()),
                is_unread: Some(true),
                limit: Some(50),
                ..Default::default()
            },
        )
        .unwrap();
        let unread_ms = t0.elapsed().as_secs_f64() * 1000.0;

        let t1 = std::time::Instant::now();
        let r2 = search_emails(
            &conn,
            &SearchQuery {
                account_id: Some("acc1".into()),
                from: Some("newsletter-10".into()),
                limit: Some(50),
                ..Default::default()
            },
        )
        .unwrap();
        let from_ms = t1.elapsed().as_secs_f64() * 1000.0;

        assert_eq!(r1.emails.len(), 50);
        assert_eq!(r2.emails.len(), 50);
        eprintln!(
            "10WH_BENCH search_emails_100k: is_unread={unread_ms:.2}ms (total={}) from_prefilter={from_ms:.2}ms (total={})",
            r1.total_count, r2.total_count
        );
    }
}
