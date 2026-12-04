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
    assert_eq!(all.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(), ["em2", "em9", "em1"]);
    assert_eq!(all[1].account_email, "other@example.com");
    assert_eq!(all[1].smart_category.as_deref(), Some("promotion"));

    let later = list_all_inboxes(&ctx, Some("2024-01-15T10:00:00Z"), true, 10, 0).unwrap();
    assert_eq!(later.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(), ["em9", "em2"]);
}

#[test]
fn an_account_kept_from_the_assistant_is_left_out_of_its_inbox_and_bodies() {
    let ctx = fixture();
    ctx.with_db(|conn| {
        conn.execute("UPDATE emails SET body_text = 'private' WHERE id = 'em1'", [])?;
        conn.execute(
            "INSERT INTO app_settings (key, value) VALUES (?1, '[\"acc1\"]')",
            [crate::read::AI_EXCLUDED_KEY],
        )?;
        Ok(())
    })
    .unwrap();
    assert!(list_all_inboxes(&ctx, None, false, 10, 0).unwrap().iter().all(|m| m.account_id != "acc1"));
    assert_eq!(body_text(&ctx, "em1").unwrap(), None);
}

#[test]
fn body_text_reads_a_stored_body_or_none() {
    let ctx = fixture();
    ctx.with_db(|conn| Ok(conn.execute("UPDATE emails SET body_text = 'hello body' WHERE id = 'em1'", [])?)).unwrap();
    assert_eq!(body_text(&ctx, "em1").unwrap().as_deref(), Some("hello body"));
    assert_eq!(body_text(&ctx, "em2").unwrap(), None);
    assert_eq!(body_text(&ctx, "missing").unwrap(), None);
}
