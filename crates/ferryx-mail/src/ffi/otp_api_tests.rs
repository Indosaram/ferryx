use super::*;
use std::ffi::{CStr, CString};
use std::sync::mpsc;
use std::time::Duration;

#[derive(Debug)]
struct Captured {
    ok: bool,
    payload: Vec<u8>,
}

unsafe extern "C" fn capture(ok: bool, payload: *const c_char, data: *mut c_void) {
    // The callback owns the sender, including if the receiver times out.
    let sender = unsafe { Box::from_raw(data.cast::<mpsc::Sender<Captured>>()) };
    let payload = unsafe { CStr::from_ptr(payload) }.to_bytes().to_owned();
    // A send error means the receiving test already failed its bounded callback
    // wait; a late callback must release its sender without unwinding across C.
    let _ = sender.send(Captured { ok, payload });
}

fn extract(query: &str) -> serde_json::Value {
    extract_for_origin(query, Some("https://example.com"))
}

fn extract_for_origin(query: &str, page_origin: Option<&str>) -> serde_json::Value {
    extract_with(query, page_origin, 600, |_| {}).expect("accepted")
}

/// Runs one OTP extraction against seeded mail whose em1 (acc1, sender@example.com)
/// carries a fresh code. `prepare` edits the seeded database first. `None` means the
/// call was rejected without a callback.
fn extract_with(
    query: &str,
    page_origin: Option<&str>,
    max_age_seconds: i64,
    prepare: impl FnOnce(&rusqlite::Connection),
) -> Option<serde_json::Value> {
    let _guard = crate::test_support::global_ctx_guard();
    let pool = crate::test_support::pool_with_seeded_data();
    pool.get().unwrap().execute(
        "UPDATE emails SET subject = 'Verification code 123456', body_text = 'Your verification code is 123456', date = ?1 WHERE id = 'em1'",
        [Utc::now().to_rfc3339()],
    ).unwrap();
    prepare(&pool.get().unwrap());
    crate::state::set_ctx(crate::test_support::ctx_arc(pool)).unwrap();
    let query = CString::new(query).unwrap();
    let origin = page_origin.map(|o| CString::new(o).unwrap());
    let (sender, receiver) = mpsc::channel::<Captured>();
    let data = Box::into_raw(Box::new(sender));
    let accepted = MahoMailExtractOtp(
        std::ptr::null(),
        std::ptr::null(),
        query.as_ptr(),
        max_age_seconds,
        origin.as_ref().map_or(std::ptr::null(), |o| o.as_ptr()),
        Some(capture),
        data.cast(),
    );
    if !accepted {
        // Rejected calls never transfer ownership to a callback.
        drop(unsafe { Box::from_raw(data) });
        crate::state::clear_ctx_for_test();
        return None;
    }
    let result = receiver.recv_timeout(Duration::from_secs(10));
    crate::state::clear_ctx_for_test();
    let Captured { ok, payload } = result.expect("OTP callback");
    let payload = String::from_utf8(payload).expect("UTF-8 callback payload");
    assert!(ok, "{payload}");
    Some(serde_json::from_str(&payload).expect("one JSON parse"))
}

#[test]
fn otp_ffi_empty_callback_is_array() {
    assert_eq!(extract("no-matching-message"), json!([]));
}

#[test]
fn otp_ffi_page_origin_binds_sender_domain() {
    // Seeded em1 comes from sender@example.com and links nothing, so a known
    // origin keeps the code only on a sender-domain match (SenderExact); a
    // mismatched origin is Unrelated, which extract.rs drops entirely.
    let code = json!([
        {"field": "otp", "name": "one-time-code", "value": "123456"},
        {"field": "code", "name": "one-time-code", "value": "123456"}
    ]);
    assert_eq!(
        extract_for_origin("Verification code", Some("https://example.com")),
        code
    );
    assert_eq!(
        extract_for_origin("Verification code", Some("https://login.example.com")),
        code
    );
    assert_eq!(
        extract_for_origin("Verification code", Some("https://evil.test")),
        json!([])
    );
}

#[test]
fn otp_ffi_requires_a_page_origin() {
    assert_eq!(extract_with("Verification code", None, 600, |_| {}), None);
    assert_eq!(
        extract_with("Verification code", Some(""), 600, |_| {}),
        None
    );
}

#[test]
fn otp_ffi_rejects_negative_age_and_caps_large_ones() {
    assert_eq!(capped_otp_age(-1), None);
    assert_eq!(capped_otp_age(30), Some(30));
    assert_eq!(capped_otp_age(i64::MAX), Some(MAX_OTP_AGE_SECONDS));
    assert_eq!(
        extract_with("Verification code", Some("https://example.com"), -1, |_| {}),
        None
    );
    // A code older than the cap is not found even when the caller asks for a day.
    let old = extract_with(
        "Verification code",
        Some("https://example.com"),
        86_400,
        |conn| {
            conn.execute(
                "UPDATE emails SET date = ?1 WHERE id = 'em1'",
                [
                    (Utc::now() - chrono::Duration::seconds(MAX_OTP_AGE_SECONDS + 600))
                        .to_rfc3339(),
                ],
            )
            .unwrap();
        },
    );
    assert_eq!(old, Some(json!([])));
}

#[test]
fn otp_ffi_skips_accounts_excluded_from_the_assistant() {
    let excluded = extract_with(
        "Verification code",
        Some("https://example.com"),
        600,
        |conn| {
            conn.execute(
                "INSERT INTO app_settings (key, value) VALUES (?1, '[\"acc1\"]')
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                [crate::read::AI_EXCLUDED_KEY],
            )
            .unwrap();
        },
    );
    assert_eq!(excluded, Some(json!([])));
}

#[test]
fn otp_ffi_matching_callback_is_array() {
    assert_eq!(
        extract("Verification code"),
        json!([
            {"field": "otp", "name": "one-time-code", "value": "123456"},
            {"field": "code", "name": "one-time-code", "value": "123456"}
        ])
    );
}

#[test]
fn maybe_emit_otp_dedupes_and_honors_excluded_accounts() {
    assert!(record_emitted_otp("dedup-email-1", "654321"));
    assert!(
        !record_emitted_otp("dedup-email-1", "654321"),
        "identical (email_id, code) must be suppressed on second emit"
    );
    assert!(
        record_emitted_otp("dedup-email-1", "999888"),
        "a different code on the same email is still allowed"
    );

    let pool = crate::test_support::pool_with_seeded_data();
    pool.get()
        .unwrap()
        .execute(
            "UPDATE emails SET subject = 'Your login code is 777888', date = ?1, is_read = 0 WHERE id = 'em1'",
            [Utc::now().to_rfc3339()],
        )
        .unwrap();
    pool.get()
        .unwrap()
        .execute(
            "INSERT INTO app_settings (key, value) VALUES (?1, '[\"acc1\"]')
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            [crate::read::AI_EXCLUDED_KEY],
        )
        .unwrap();
    let ctx = crate::test_support::ctx_arc(pool);
    // Excluded account must not record/emit an OTP.
    maybe_emit_otp_for_email(&ctx, "acc1", "em1");
    assert!(
        record_emitted_otp("em1", "777888"),
        "excluded account must not have recorded the OTP"
    );
}

#[test]
fn otp_query_uses_idx_emails_date_and_handles_mixed_timezone_offsets() {
    let pool = crate::test_support::pool_with_seeded_data();
    let conn = pool.get().unwrap();
    let cutoff = Utc::now() - chrono::Duration::seconds(600);
    let (sql, params) = build_otp_query(cutoff, None, None, None);

    let plan: Vec<String> = {
        let mut stmt = conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
        let rows = stmt
            .query_map(rusqlite::params_from_iter(params.clone()), |row| {
                row.get::<_, String>(3)
            })
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        rows
    };
    assert!(
        plan.iter().any(|line| line.contains("idx_emails_date")),
        "OTP query must use idx_emails_date: {plan:?}"
    );
    assert!(
        !plan.iter().any(|line| line.contains("TEMP B-TREE")),
        "OTP query must not use TEMP B-TREE: {plan:?}"
    );

    // Verify mixed timezone offsets (UTC-12:00 and UTC+09:00) within the window are matched,
    // while an email 2 hours old (inside the 14h sargable margin but outside 10m cutoff) is excluded.
    let minus_12 = chrono::FixedOffset::west_opt(12 * 3600).unwrap();
    let plus_9 = chrono::FixedOffset::east_opt(9 * 3600).unwrap();
    let fresh_neg = (Utc::now() - chrono::Duration::seconds(60))
        .with_timezone(&minus_12)
        .to_rfc3339();
    let fresh_pos = (Utc::now() - chrono::Duration::seconds(120))
        .with_timezone(&plus_9)
        .to_rfc3339();
    let stale_in_margin = (Utc::now() - chrono::Duration::hours(2)).to_rfc3339();

    conn.execute(
        "UPDATE emails SET date = ?1, subject = 'OTP neg12' WHERE id = 'em1'",
        [&fresh_neg],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO emails (id, account_id, folder_id, uid, subject, from_address, date, snippet, is_read, is_starred, is_draft, has_attachments, raw_size, created_at)
         VALUES ('em-pos9', 'acc1', 'fold1', 9001, 'OTP pos9', 'sender@example.com', ?1, 'code 222222', 0, 0, 0, 0, 100, ?1)",
        [&fresh_pos],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO emails (id, account_id, folder_id, uid, subject, from_address, date, snippet, is_read, is_starred, is_draft, has_attachments, raw_size, created_at)
         VALUES ('em-stale', 'acc1', 'fold1', 9002, 'OTP stale', 'sender@example.com', ?1, 'code 333333', 0, 0, 0, 0, 100, ?1)",
        [&stale_in_margin],
    )
    .unwrap();

    let subjects: Vec<String> = {
        let mut stmt = conn.prepare(&sql).unwrap();
        let rows = stmt
            .query_map(rusqlite::params_from_iter(params), |row| {
                row.get::<_, String>(0)
            })
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        rows
    };
    assert!(
        subjects.iter().any(|s| s == "OTP neg12"),
        "UTC-12:00 fresh email missing: {subjects:?}"
    );
    assert!(
        subjects.iter().any(|s| s == "OTP pos9"),
        "UTC+09:00 fresh email missing: {subjects:?}"
    );
    assert!(
        !subjects.iter().any(|s| s == "OTP stale"),
        "2-hour-old email must be filtered out: {subjects:?}"
    );
}

#[test]
#[ignore = "10WH benchmark"]
fn bench_10wh_otp_query_50k_emails() {
    let pool = crate::test_support::pool_with_seeded_data();
    let conn = pool.get().unwrap();
    let now = Utc::now();
    {
        let tx = conn.unchecked_transaction().unwrap();
        let mut stmt = tx
            .prepare(
                "INSERT INTO emails (id, account_id, folder_id, uid, subject, from_address, date, snippet, is_read, is_starred, is_draft, has_attachments, raw_size, created_at)
                 VALUES (?1, 'acc1', 'fold1', ?2, 'Old mail', 'a@example.com', ?3, 'body', 1, 0, 0, 0, 100, ?3)",
            )
            .unwrap();
        for i in 0..50_000_i64 {
            let dt = (now - chrono::Duration::minutes(30 + i)).to_rfc3339();
            stmt.execute(rusqlite::params![format!("bulk-{i}"), 10_000 + i, dt])
                .unwrap();
        }
        drop(stmt);
        tx.commit().unwrap();
    }
    let cutoff = now - chrono::Duration::seconds(600);
    let (sql, params) = build_otp_query(cutoff, None, None, None);

    let t0 = std::time::Instant::now();
    for _ in 0..50 {
        let mut stmt = conn.prepare_cached(&sql).unwrap();
        let count = stmt
            .query_map(rusqlite::params_from_iter(params.clone()), |row| {
                row.get::<_, String>(0)
            })
            .unwrap()
            .count();
        assert!(count <= 20);
    }
    let avg_us = t0.elapsed().as_micros() as f64 / 50.0;
    println!("10WH_BENCH otp_query_50k_emails avg_us={avg_us:.2}");
}
