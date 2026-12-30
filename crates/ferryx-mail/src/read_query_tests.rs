// Copyright 2026 Maho Browser. All rights reserved.
// Real migrated SQLCipher fixtures; no network or process-global context.
#![allow(clippy::disallowed_methods)]

use super::*;
use serde_json::{json, Value};

fn fixture() -> AppCtx {
    crate::test_support::ctx(crate::test_support::pool_with_seeded_data())
}

fn search(ctx: &AppCtx, input: Value) -> SearchResult {
    let params: SearchParams = serde_json::from_value(input).unwrap();
    search_emails(ctx, &params).unwrap()
}

fn assert_ids(result: SearchResult, expected: &[&str]) {
    assert_eq!(result.total_count, expected.len() as i64);
    assert_eq!(
        result
            .emails
            .iter()
            .map(|e| e.id.as_str())
            .collect::<Vec<_>>(),
        expected
    );
}

#[test]
fn audit_s01_missing_message_id_folder() {
    let ctx = fixture();
    ctx.pool
        .get()
        .unwrap()
        .execute("UPDATE emails SET message_id=NULL WHERE id='em1'", [])
        .unwrap();
    let emails = list_local_emails(&ctx, "acc1", "fold1", 10, 0).unwrap();
    assert_eq!(emails.len(), 2);
    let value = serde_json::to_value(emails.iter().find(|e| e.id == "em1").unwrap()).unwrap();
    assert!(value["message_id"].is_null() || value["message_id"] == "");
}

#[test]
fn audit_s01_missing_message_id_detail() {
    let ctx = fixture();
    ctx.pool
        .get()
        .unwrap()
        .execute("UPDATE emails SET message_id=NULL WHERE id='em1'", [])
        .unwrap();
    let detail = get_email_blocking(&ctx, "em1").unwrap();
    assert_eq!(detail.email.id, "em1");
    let value = serde_json::to_value(detail).unwrap();
    assert!(value["email"]["message_id"].is_null() || value["email"]["message_id"] == "");
}

#[test]
fn audit_s01_missing_message_id_search() {
    let ctx = fixture();
    ctx.pool
        .get()
        .unwrap()
        .execute("UPDATE emails SET message_id=NULL WHERE id='em1'", [])
        .unwrap();
    assert_ids(search(&ctx, json!({"query":"Hello"})), &["em2", "em1"]);
}

macro_rules! structured_filter {
    ($name:ident, $input:expr, $expected:expr) => {
        #[test]
        fn $name() {
            let ctx = fixture();
            ctx.pool
                .get()
                .unwrap()
                .execute("UPDATE emails SET has_attachments=1 WHERE id='em2'", [])
                .unwrap();
            assert_ids(search(&ctx, $input), $expected);
        }
    };
}

structured_filter!(
    audit_s05_unread_view,
    json!({"query":"", "is_unread":true}),
    &["em1"]
);
structured_filter!(
    audit_s05_starred_view,
    json!({"query":"", "is_starred":true}),
    &["em2"]
);
structured_filter!(
    audit_s05_from,
    json!({"query":"Hello", "from":"sender@example.com"}),
    &["em1"]
);
structured_filter!(
    audit_s05_to,
    json!({"query":"Hello", "to":"sender@example.com"}),
    &["em2"]
);
structured_filter!(
    audit_s05_subject,
    json!({"query":"Hello", "subject":"Re:"}),
    &["em2"]
);
structured_filter!(
    audit_s05_attachment,
    json!({"query":"Hello", "has_attachment":true}),
    &["em2"]
);
structured_filter!(
    audit_s05_date_from,
    json!({"query":"Hello", "date_from":"2024-01-16"}),
    &[]
);
structured_filter!(
    audit_s05_date_to,
    json!({"query":"Hello", "date_to":"2024-01-14"}),
    &[]
);
structured_filter!(
    audit_s05_explicit_overrides_operator,
    json!({"query":"from:user@example.com Hello", "from":"sender@example.com"}),
    &["em1"]
);
structured_filter!(
    audit_s05_false_overrides_unread,
    json!({"query":"is:unread Hello", "is_unread":false}),
    &["em2"]
);
structured_filter!(
    audit_s05_false_starred,
    json!({"query":"Hello", "is_starred":false}),
    &["em1"]
);
structured_filter!(
    audit_s05_false_attachment,
    json!({"query":"Hello", "has_attachment":false}),
    &["em1"]
);

#[test]
fn audit_s12_in_inbox_without_text() {
    assert_ids(
        search(&fixture(), json!({"query":"in:inbox"})),
        &["em2", "em1"],
    );
}

#[test]
fn audit_s12_in_inbox_with_text() {
    assert_ids(
        search(&fixture(), json!({"query":"in:inbox Hello"})),
        &["em2", "em1"],
    );
}

#[test]
fn audit_s12_is_read() {
    assert_ids(
        search(&fixture(), json!({"query":"is:read Hello"})),
        &["em2"],
    );
}

#[test]
fn audit_s12_is_read_without_text() {
    assert_ids(search(&fixture(), json!({"query":"is:read"})), &["em2"]);
}

fn raw_dates(ctx: &AppCtx) {
    // Offset makes em1 older despite its later local calendar day and lexical weekday.
    let conn = ctx.pool.get().unwrap();
    conn.execute(
        "UPDATE emails SET date='Sun, 06 Sep 2026 00:30:00 +0900' WHERE id='em1'",
        [],
    )
    .unwrap();
    conn.execute(
        "UPDATE emails SET date='Sat, 05 Sep 2026 20:00:00 +0000' WHERE id='em2'",
        [],
    )
    .unwrap();
}

#[test]
fn audit_s11_rfc2822_before() {
    let ctx = fixture();
    raw_dates(&ctx);
    assert_ids(
        search(&ctx, json!({"query":"before:2026-09-06"})),
        &["em2", "em1"],
    );
}

#[test]
fn audit_s11_rfc2822_after_excludes_older() {
    let ctx = fixture();
    raw_dates(&ctx);
    assert_ids(search(&ctx, json!({"query":"after:2026-09-06"})), &[]);
}

#[test]
fn audit_s11_rfc2822_search_order_and_pagination() {
    let ctx = fixture();
    raw_dates(&ctx);
    for (offset, expected) in [(0, "em2"), (1, "em1")] {
        let result = search(&ctx, json!({"query":"Hello", "limit":1, "offset":offset}));
        assert_eq!(result.total_count, 2);
        assert_eq!(result.emails.len(), 1);
        assert_eq!(result.emails[0].id, expected);
    }
}

#[test]
fn audit_s11_rfc2822_thread_order() {
    let ctx = fixture();
    raw_dates(&ctx);
    let emails = list_thread(&ctx, "acc1", "<msg1@example.com>").unwrap();
    assert_eq!(
        emails.iter().map(|e| e.id.as_str()).collect::<Vec<_>>(),
        ["em1", "em2"]
    );
}

#[test]
fn audit_s10_future_snooze_hidden_from_folder_before_pagination() {
    let ctx = fixture();
    ctx.pool
        .get()
        .unwrap()
        .execute(
            "UPDATE emails SET snoozed_until='9999-01-01T00:00:00.000Z' WHERE id='em2'",
            [],
        )
        .unwrap();
    let emails = list_local_emails(&ctx, "acc1", "fold1", 1, 0).unwrap();
    assert_eq!(
        emails.iter().map(|e| e.id.as_str()).collect::<Vec<_>>(),
        ["em1"]
    );
}

#[test]
fn audit_s10_future_snooze_hidden_from_search_and_count() {
    let ctx = fixture();
    ctx.pool
        .get()
        .unwrap()
        .execute(
            "UPDATE emails SET snoozed_until='9999-01-01T00:00:00.000Z' WHERE id='em2'",
            [],
        )
        .unwrap();
    assert_ids(search(&ctx, json!({"query":"Hello", "limit":1})), &["em1"]);
}

#[test]
fn audit_s10_expired_snooze_visible_without_scheduler_tick() {
    let ctx = fixture();
    ctx.pool
        .get()
        .unwrap()
        .execute(
            "UPDATE emails SET snoozed_until='2000-01-01T00:00:00.000Z' WHERE id='em2'",
            [],
        )
        .unwrap();
    assert_eq!(
        list_local_emails(&ctx, "acc1", "fold1", 10, 0)
            .unwrap()
            .len(),
        2
    );
    assert_ids(search(&ctx, json!({"query":"Hello"})), &["em2", "em1"]);
}

#[test]
fn all_inboxes_merges_accounts_newest_first_and_honors_after() {
    let ctx = fixture();
    ctx.with_db(|conn| {
        conn.execute("INSERT INTO folders (id, account_id, name, path, folder_type) VALUES ('fold3', 'acc2', 'INBOX', 'INBOX', 'inbox')", [])?;
        conn.execute(
            "INSERT INTO emails (id, account_id, folder_id, uid, message_id, subject, from_address, to_addresses, date, snippet, is_read, is_starred, is_draft, has_attachments, raw_size, smart_category)
             VALUES ('em9', 'acc2', 'fold3', 9, '<msg9@example.com>', 'Other account', 'x@example.com', '[]', '2024-01-15T10:30:00Z', 'other', 0, 0, 0, 0, 1, 'promotion')",
            [],
        )?;
        Ok(())
    })
    .unwrap();

    let all = list_all_inboxes(&ctx, None, false, 10, 0).unwrap();
    assert_eq!(
        all.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
        ["em2", "em9", "em1"]
    );
    assert_eq!(all[1].account_email, "other@example.com");
    assert_eq!(all[1].smart_category.as_deref(), Some("promotion"));

    let later = list_all_inboxes(&ctx, Some("2024-01-15T10:00:00Z"), true, 10, 0).unwrap();
    assert_eq!(
        later.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
        ["em9", "em2"]
    );
}

#[test]
fn an_account_kept_from_the_assistant_is_left_out_of_its_inbox_and_bodies() {
    let ctx = fixture();
    ctx.with_db(|conn| {
        conn.execute(
            "UPDATE emails SET body_text = 'private' WHERE id = 'em1'",
            [],
        )?;
        conn.execute(
            "INSERT INTO app_settings (key, value) VALUES (?1, '[\"acc1\"]')",
            [crate::read::AI_EXCLUDED_KEY],
        )?;
        Ok(())
    })
    .unwrap();
    assert!(list_all_inboxes(&ctx, None, false, 10, 0)
        .unwrap()
        .iter()
        .all(|m| m.account_id != "acc1"));
    assert_eq!(body_text(&ctx, "em1").unwrap(), None);
}

#[test]
fn body_text_reads_a_stored_body_or_none() {
    let ctx = fixture();
    ctx.with_db(|conn| {
        Ok(conn.execute(
            "UPDATE emails SET body_text = 'hello body' WHERE id = 'em1'",
            [],
        )?)
    })
    .unwrap();
    assert_eq!(
        body_text(&ctx, "em1").unwrap().as_deref(),
        Some("hello body")
    );
    assert_eq!(body_text(&ctx, "em2").unwrap(), None);
    assert_eq!(body_text(&ctx, "missing").unwrap(), None);
}

#[test]
fn unread_summary_counts_inbox_unread_only_and_excludes_snoozed() {
    let ctx = fixture();
    ctx.with_db(|conn| {
        // Seeded fold1 is inbox with em1 (unread) and em2 (read).
        conn.execute("UPDATE emails SET is_read = 0 WHERE id IN ('em1', 'em2')", [])?;
        conn.execute("UPDATE emails SET snoozed_until = '2999-01-01T00:00:00Z' WHERE id = 'em2'", [])?;
        conn.execute(
            "INSERT INTO folders (id, account_id, name, path, folder_type) VALUES ('fold-trash', 'acc1', 'Trash', 'Trash', 'trash')",
            [],
        )?;
        conn.execute(
            "INSERT INTO emails (id, account_id, folder_id, uid, message_id, subject, from_address, to_addresses, date, snippet, is_read, is_starred, is_draft, has_attachments, raw_size)
             VALUES ('em-trash', 'acc1', 'fold-trash', 99, '<t@x>', 'Junk', 'j@x', '[]', '2024-01-15T10:00:00Z', 'j', 0, 0, 0, 0, 1)",
            [],
        )?;
        Ok(())
    })
    .unwrap();

    let summary = get_unread_summary(&ctx).unwrap();
    assert_eq!(summary.total_unread, 1);
    assert_eq!(summary.by_account.len(), 1);
    assert_eq!(summary.by_account[0].account_id, "acc1");
    assert_eq!(summary.by_account[0].unread, 1);
}

fn exclude(ctx: &AppCtx, accounts: &str) {
    ctx.with_db(|conn| {
        conn.execute(
            "INSERT INTO app_settings (key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            rusqlite::params![crate::read::AI_EXCLUDED_KEY, accounts],
        )?;
        Ok(())
    })
    .unwrap();
}

#[test]
fn assistant_may_read_follows_the_exclusion_setting_and_fails_closed() {
    let ctx = fixture();
    assert!(assistant_may_read(&ctx, "acc1").unwrap());
    exclude(&ctx, "[\"acc1\"]");
    assert!(!assistant_may_read(&ctx, "acc1").unwrap());
    assert!(assistant_may_read(&ctx, "acc2").unwrap());
    let refused = ctx
        .with_db(|c| require_assistant_may_read(c, "acc1"))
        .unwrap_err();
    assert!(
        refused.to_string().contains(ASSISTANT_EXCLUDED),
        "{refused}"
    );
    exclude(&ctx, "not json");
    assert!(
        assistant_may_read(&ctx, "acc2").is_err(),
        "a malformed setting never reads as 'nothing excluded'"
    );
    exclude(&ctx, "");
    assert!(assistant_may_read(&ctx, "acc1").unwrap());
}

#[test]
fn assistant_search_refuses_or_drops_excluded_accounts() {
    let ctx = fixture();
    exclude(&ctx, "[\"acc1\"]");
    let explicit = SearchParams {
        query: "Hello".into(),
        account_id: Some("acc1".into()),
        ..Default::default()
    };
    assert!(search_emails_for_assistant(&ctx, &explicit).is_err());
    let all = SearchParams {
        query: "Hello".into(),
        ..Default::default()
    };
    let result = search_emails_for_assistant(&ctx, &all).unwrap();
    assert!(result.emails.is_empty());
    assert_eq!(result.total_count, 0);
    // The owner's own search is unchanged.
    assert_eq!(search_emails(&ctx, &all).unwrap().emails.len(), 2);
}

#[test]
fn assistant_get_email_is_refused_for_an_excluded_account() {
    let ctx = std::sync::Arc::new(fixture());
    exclude(&ctx, "[\"acc1\"]");
    let rt = crate::runtime::runtime().unwrap();
    let error = rt
        .block_on(get_email_for_assistant(ctx.clone(), "em1"))
        .unwrap_err();
    assert!(error.to_string().contains(ASSISTANT_EXCLUDED), "{error}");
    assert!(rt
        .block_on(get_email_for_assistant(ctx, "missing"))
        .is_err());
}

#[test]
fn hub_cursor_walks_insert_order_without_losing_ties_or_late_mail() {
    let ctx = fixture();
    let now = chrono::Utc::now();
    let at = |minutes: i64| (now - chrono::Duration::minutes(minutes)).to_rfc3339();
    let future = (now + chrono::Duration::days(365)).to_rfc3339();
    ctx.with_db(|conn| {
        // Same second for em1/em2 (a tie the old strict date cursor could drop).
        conn.execute("UPDATE emails SET date = ?1 WHERE id IN ('em1', 'em2')", [at(5)])?;
        conn.execute("INSERT INTO folders (id, account_id, name, path, folder_type) VALUES ('fold3', 'acc2', 'INBOX', 'INBOX', 'inbox')", [])?;
        // A future-dated message, then a late one dated earlier than everything else.
        for (id, uid, date) in [("emF", 10, future.clone()), ("emL", 11, at(600))] {
            conn.execute(
                "INSERT INTO emails (id, account_id, folder_id, uid, message_id, subject, from_address, to_addresses, date, snippet, is_read, is_starred, is_draft, has_attachments, raw_size)
                 VALUES (?1, 'acc2', 'fold3', ?2, ?3, 's', 'x@example.com', '[]', ?4, 'x', 0, 0, 0, 0, 1)",
                rusqlite::params![id, uid, format!("<{id}@x>"), date],
            )?;
        }
        // Years-old backfill is not hub news.
        conn.execute(
            "INSERT INTO emails (id, account_id, folder_id, uid, message_id, subject, from_address, to_addresses, date, snippet, is_read, is_starred, is_draft, has_attachments, raw_size)
             VALUES ('emOld', 'acc2', 'fold3', 12, '<old@x>', 's', 'x@example.com', '[]', '2019-01-01T00:00:00Z', 'x', 0, 0, 0, 0, 1)",
            [],
        )?;
        Ok(())
    })
    .unwrap();

    let first = inbox_after_seq(&ctx, 0, None, 1).unwrap();
    assert_eq!(
        first.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
        ["em1"]
    );
    let rest = inbox_after_seq(&ctx, first[0].seq, None, 10).unwrap();
    // The tie partner, the future-dated message (which no longer freezes the cursor) and the
    // late message all follow in insert order; the old backfill does not.
    assert_eq!(
        rest.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
        ["em2", "emF", "emL"]
    );
    assert!(rest.windows(2).all(|w| w[0].seq < w[1].seq));
    assert!(!rest[1].inserted_at.is_empty());
    let last = rest.last().unwrap().seq;
    assert!(inbox_after_seq(&ctx, last, None, 10).unwrap().is_empty());

    // Excluded accounts are never collected.
    exclude(&ctx, "[\"acc2\"]");
    assert_eq!(
        inbox_after_seq(&ctx, 0, None, 10)
            .unwrap()
            .iter()
            .map(|m| m.id.as_str())
            .collect::<Vec<_>>(),
        ["em1", "em2"]
    );
}

#[test]
fn hydrate_remote_search_envelopes_inserts_without_advancing_last_synced_uid() {
    let ctx = fixture();
    ctx.with_db(|conn| {
        conn.execute(
            "UPDATE folders SET last_synced_uid = 10 WHERE id = 'fold1'",
            [],
        )?;
        let env = ferryx_mail_core::imap_client::ImapEnvelope {
            internal_date: None,
            uid: 500,
            remote_id: None,
            message_id: "<remote-500@example.com>".to_string(),
            in_reply_to: None,
            subject: "Weekly digest from server".to_string(),
            from_address: "newsletter@example.com".to_string(),
            from_name: Some("Digest".to_string()),
            to_addresses: vec!["user@example.com".to_string()],
            cc_addresses: vec![],
            date: "2023-05-01T12:00:00Z".to_string(),
            flags: vec!["Seen".to_string()],
            size: 1200,
            has_attachments: false,
            attachments: vec![],
        };
        let hydrated = hydrate_remote_search_envelopes(conn, "acc1", "fold1", &[env]).unwrap();
        assert_eq!(hydrated, 1);

        let last_uid: i64 = conn.query_row(
            "SELECT last_synced_uid FROM folders WHERE id = 'fold1'",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(
            last_uid, 10,
            "remote search hydration must not advance last_synced_uid"
        );

        let smart_cat: Option<String> = conn.query_row(
            "SELECT smart_category FROM emails WHERE uid = 500",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(smart_cat.as_deref(), Some("newsletter"));
        Ok(())
    })
    .unwrap();
}

#[test]
fn hydrate_remote_search_envelopes_batches_dedupes_and_tolerates_outer_tx() {
    let ctx = fixture();
    ctx.with_db(|conn| {
        conn.execute("DELETE FROM emails WHERE folder_id = 'fold1'", [])?;
        assert_eq!(
            hydrate_remote_search_envelopes(conn, "acc1", "fold1", &[]).unwrap(),
            0
        );

        let batch: Vec<ferryx_mail_core::imap_client::ImapEnvelope> = (0..50_u32)
            .map(|i| ferryx_mail_core::imap_client::ImapEnvelope {
                internal_date: None,
                uid: 0,
                remote_id: Some(format!("remote-msg-{i}")),
                message_id: format!("<batch-{i}@example.com>"),
                in_reply_to: None,
                subject: format!("Batch subject {i}"),
                from_address: "alice@example.com".to_string(),
                from_name: Some("Alice".to_string()),
                to_addresses: vec!["user@example.com".to_string()],
                cc_addresses: vec![],
                date: "2026-12-30T10:00:00Z".to_string(),
                flags: vec![],
                size: 512,
                has_attachments: false,
                attachments: vec![],
            })
            .collect();

        let first = hydrate_remote_search_envelopes(conn, "acc1", "fold1", &batch).unwrap();
        assert_eq!(first, 50);
        // Re-hydrating identical remote_ids must be idempotent (0 new inserts).
        let second = hydrate_remote_search_envelopes(conn, "acc1", "fold1", &batch).unwrap();
        assert_eq!(second, 0);

        // Calling inside an already-open transaction must not fail with nested BEGIN.
        let tx = conn.unchecked_transaction()?;
        let nested_env = ferryx_mail_core::imap_client::ImapEnvelope {
            internal_date: None,
            uid: 9999,
            remote_id: None,
            message_id: "<nested-9999@example.com>".to_string(),
            in_reply_to: None,
            subject: "Nested tx".to_string(),
            from_address: "bob@example.com".to_string(),
            from_name: None,
            to_addresses: vec![],
            cc_addresses: vec![],
            date: "2026-12-30T11:00:00Z".to_string(),
            flags: vec![],
            size: 100,
            has_attachments: false,
            attachments: vec![],
        };
        let nested = hydrate_remote_search_envelopes(&tx, "acc1", "fold1", &[nested_env]).unwrap();
        assert_eq!(nested, 1);
        tx.commit()?;
        Ok(())
    })
    .unwrap();
}

#[test]
fn list_all_inboxes_uses_date_index_and_normalizes_offset_cursor() {
    let ctx = fixture();
    // 2024-01-15T19:00:00+09:00 == 2024-01-15T10:00:00Z (em1), so only em2 (11:00Z) is strictly after.
    let later = list_all_inboxes(&ctx, Some("2024-01-15T19:00:00+09:00"), false, 10, 0).unwrap();
    assert_eq!(
        later.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
        ["em2"]
    );

    ctx.with_db(|conn| {
        let mut stmt = conn.prepare(
            "EXPLAIN QUERY PLAN
             SELECT e.id FROM emails e
             JOIN folders f ON f.id = e.folder_id
             JOIN accounts a ON a.id = e.account_id
             WHERE f.folder_type = 'inbox' AND e.is_draft = 0
               AND (e.snoozed_until IS NULL OR julianday(e.snoozed_until) <= julianday('now'))
               AND (?1 IS NULL OR e.date > ?1)
             ORDER BY e.date DESC, e.id DESC
             LIMIT ?2 OFFSET ?3",
        )?;
        let plan = stmt
            .query_map(
                rusqlite::params![Option::<String>::None, 50_i64, 0_i64],
                |r| r.get::<_, String>(3),
            )?
            .collect::<std::result::Result<Vec<_>, _>>()?
            .join("\n");
        assert!(
            plan.contains("idx_emails_date"),
            "expected idx_emails_date in list_all_inboxes plan:\n{plan}"
        );
        Ok(())
    })
    .unwrap();
}

#[test]
#[ignore = "10WH benchmark"]
fn bench_10wh_hydrate_remote_search_200_envelopes() {
    let ctx = fixture();
    let batch: Vec<ferryx_mail_core::imap_client::ImapEnvelope> = (0..200_u32)
        .map(|i| ferryx_mail_core::imap_client::ImapEnvelope {
            internal_date: None,
            uid: 0,
            remote_id: Some(format!("bench-remote-{i}")),
            message_id: format!("<bench-{i}@example.com>"),
            in_reply_to: None,
            subject: format!("Remote search hit {i}"),
            from_address: "sender@example.com".to_string(),
            from_name: Some("Sender".to_string()),
            to_addresses: vec!["user@example.com".to_string()],
            cc_addresses: vec![],
            date: "2026-12-30T12:00:00Z".to_string(),
            flags: vec!["Seen".to_string()],
            size: 2048,
            has_attachments: false,
            attachments: vec![],
        })
        .collect();

    ctx.with_db(|conn| {
        conn.execute("DELETE FROM emails WHERE folder_id = 'fold1'", [])?;
        let t0 = std::time::Instant::now();
        let inserted = hydrate_remote_search_envelopes(conn, "acc1", "fold1", &batch).unwrap();
        let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(inserted, 200);
        println!(
            "10WH_BENCH hydrate_remote_search_200 inserted={inserted} elapsed_ms={elapsed_ms:.2}"
        );
        Ok(())
    })
    .unwrap();
}

#[test]
#[ignore = "10WH benchmark"]
fn bench_10wh_list_all_inboxes_50k() {
    let ctx = fixture();
    ctx.with_db(|conn| {
        let tx = conn.unchecked_transaction()?;
        {
            let mut stmt = tx.prepare(
                "INSERT INTO emails (id, account_id, folder_id, uid, message_id, subject, from_address, to_addresses, date, snippet, is_read, is_starred, is_draft, has_attachments, raw_size)
                 VALUES (?1, 'acc1', 'fold1', ?2, ?3, 'Inbox msg', 'a@example.com', '[]', ?4, 's', 0, 0, 0, 0, 100)",
            )?;
            for i in 10..=50_009_i64 {
                let day = (i % 28) + 1;
                let sec = i % 60;
                stmt.execute(rusqlite::params![
                    format!("inb-{i}"),
                    i,
                    format!("<inb-{i}@x>"),
                    format!("2025-02-{day:02}T12:00:{sec:02}Z"),
                ])?;
            }
        }
        tx.commit()?;
        Ok(())
    })
    .unwrap();

    let t0 = std::time::Instant::now();
    let rows = list_all_inboxes(&ctx, None, false, 50, 0).unwrap();
    let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(rows.len(), 50);
    eprintln!("10WH_BENCH list_all_inboxes_50k: limit_50={elapsed_ms:.2}ms");
}
