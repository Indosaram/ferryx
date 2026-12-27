use super::super::{cancel_scheduled_send, retry_scheduled_send, scheduler_delivery};
use super::*;

const PHONE_ROW: &str = "phone-row";
const HOST: &str = "paired:desk";

/// A phone store holding one due `confirm` row, and the computer's store.
fn devices() -> (
    ferryx_mail_core::db::SqlitePool,
    ferryx_mail_core::db::SqlitePool,
) {
    let phone = crate::test_support::pool_with_seeded_data();
    phone
        .get()
        .unwrap()
        .execute(
            "INSERT INTO send_later (id, account_id, to_addresses, subject, body_text, scheduled_at, attachments_json, mode)
             VALUES (?1, 'acc1', '[\"to@example.test\"]', 'subject', 'text', '2026-01-01T00:00:00Z',
                     '[{\"filename\":\"a.txt\",\"mime_type\":\"text/plain\",\"data\":\"aGVsbG8=\"}]', 'confirm')",
            [PHONE_ROW],
        )
        .unwrap();
    (phone, crate::test_support::pool_with_seeded_data())
}

fn status(conn: &Connection) -> String {
    send_later_status(conn, PHONE_ROW).unwrap().unwrap()
}

fn copy(request: &HandoffRequest) -> HandoffRequest {
    serde_json::from_value(serde_json::to_value(request).unwrap()).unwrap()
}

fn host_rows(conn: &Connection) -> i64 {
    conn.query_row("SELECT COUNT(*) FROM send_later", [], |r| r.get(0))
        .unwrap()
}

#[test]
fn a_mail_too_large_to_arrive_stays_on_the_phone() {
    let (phone, _) = devices();
    let phone = phone.get().unwrap();
    phone
        .execute(
            "UPDATE send_later SET body_text = ?2 WHERE id = ?1",
            params![PHONE_ROW, "a".repeat(MAX_REQUEST_BYTES)],
        )
        .unwrap();

    assert!(begin(&phone, PHONE_ROW, HOST, "Desk", "").is_err());
    assert_eq!(status(&phone), "pending");
}

#[test]
fn ownership_commits_are_durable_and_restore_the_store_setting() {
    let (_, host) = devices();
    let host = host.get().unwrap();
    let synchronous = || -> i64 {
        host.query_row("PRAGMA synchronous", [], |r| r.get(0))
            .unwrap()
    };

    durable(&host, || {
        assert_eq!(synchronous(), 2, "FULL");
        Ok(())
    })
    .unwrap();

    assert_eq!(synchronous(), 1, "NORMAL");
}

#[test]
fn a_handing_off_row_cannot_be_sent_or_cancelled_locally() {
    let (phone, _) = devices();
    let phone = phone.get().unwrap();

    let first = begin(&phone, PHONE_ROW, HOST, "Desk", "").unwrap();
    let again = begin(&phone, PHONE_ROW, HOST, "Desk", "").unwrap();

    assert_eq!(first.schedule_id, again.schedule_id);
    assert_eq!(first.account_email, "user@example.com");
    assert_eq!(status(&phone), "handing_off");
    assert!(begin(&phone, PHONE_ROW, "paired:other", "Other", "").is_err());
    assert!(!cancel_scheduled_send(&phone, PHONE_ROW).unwrap().changed);
    assert!(
        !retry_scheduled_send(&phone, PHONE_ROW, chrono::Utc::now())
            .unwrap()
            .changed
    );
}

#[test]
fn a_lost_request_leaves_the_phone_blocked_until_the_computer_tombstones_it() {
    let (phone, host) = devices();
    let (phone, host) = (phone.get().unwrap(), host.get().unwrap());
    let request = begin(&phone, PHONE_ROW, HOST, "Desk", "").unwrap();

    assert_eq!(
        query(&host, &request.schedule_id).unwrap().state,
        "not_found"
    );
    assert_eq!(status(&phone), "handing_off");

    assert_eq!(
        cancel(&host, &request.schedule_id).unwrap().state,
        "cancelled"
    );
    let late = accept(&host, copy(&request)).unwrap();
    assert_eq!(late.state, "cancelled", "a late request is not taken");
    assert_eq!(host_rows(&host), 0);

    assert!(
        settle(&phone, PHONE_ROW, &request.schedule_id, "released", None)
            .unwrap()
            .changed
    );
    assert_eq!(status(&phone), "pending");
    // A resend that raced the release does not hand the row over again.
    assert!(begin(&phone, PHONE_ROW, HOST, "Desk", &request.schedule_id).is_err());
    assert_eq!(status(&phone), "pending");
    let next = begin(&phone, PHONE_ROW, HOST, "Desk", "").unwrap();
    assert_ne!(next.schedule_id, request.schedule_id);
    assert!(
        !settle(&phone, PHONE_ROW, &request.schedule_id, "released", None)
            .unwrap()
            .changed,
        "an old answer does not release a newer handoff"
    );
}

#[test]
fn a_request_arriving_after_the_status_query_or_twice_is_taken_once() {
    let (phone, host) = devices();
    let (phone, host) = (phone.get().unwrap(), host.get().unwrap());
    let request = begin(&phone, PHONE_ROW, HOST, "Desk", "").unwrap();
    assert_eq!(
        query(&host, &request.schedule_id).unwrap().state,
        "not_found"
    );

    // The response of the first is lost, so the phone sends the same id again.
    assert_eq!(accept(&host, copy(&request)).unwrap().state, "pending");
    assert_eq!(accept(&host, copy(&request)).unwrap().state, "pending");

    assert_eq!(host_rows(&host), 1);
    let mut changed = copy(&request);
    changed.subject = "other".into();
    let conflict = accept(&host, changed).unwrap_err().to_string();
    assert!(conflict.contains("conflict"), "{conflict}");
    assert!(
        settle(&phone, PHONE_ROW, &request.schedule_id, "pending", None)
            .unwrap()
            .changed
    );
    assert_eq!(status(&phone), "handed_off");
}

#[test]
fn cancel_during_sending_or_after_an_unknown_result_releases_nothing() {
    let (phone, host) = devices();
    let (phone, host) = (phone.get().unwrap(), host.get().unwrap());
    let request = begin(&phone, PHONE_ROW, HOST, "Desk", "").unwrap();
    let id = request.schedule_id.clone();
    accept(&host, request).unwrap();

    host.execute(
        "UPDATE send_later SET status = 'sending' WHERE id = ?1",
        [&id],
    )
    .unwrap();
    scheduler_delivery::mark_live(Some(id.clone()));
    assert_eq!(cancel(&host, &id).unwrap().state, "sending");

    host.execute(
        "UPDATE send_later SET status = 'uncertain' WHERE id = ?1",
        [&id],
    )
    .unwrap();
    assert_eq!(cancel(&host, &id).unwrap().state, "uncertain");
    // Even after the computer's own user cancels it.
    cancel_scheduled_send(&host, &id).unwrap();
    assert_eq!(cancel(&host, &id).unwrap().state, "uncertain");
}

#[test]
fn an_acknowledged_cancel_of_a_waiting_schedule_releases_it() {
    let (phone, host) = devices();
    let (phone, host) = (phone.get().unwrap(), host.get().unwrap());
    let request = begin(&phone, PHONE_ROW, HOST, "Desk", "").unwrap();
    accept(&host, copy(&request)).unwrap();

    assert_eq!(
        cancel(&host, &request.schedule_id).unwrap().state,
        "cancelled"
    );
    // The answer was lost: asking again says the same, and the request is not revived.
    assert_eq!(
        cancel(&host, &request.schedule_id).unwrap().state,
        "cancelled"
    );
    assert_eq!(accept(&host, request).unwrap().state, "cancelled");
}

#[test]
fn attachment_failures_and_a_missing_account_are_refused_without_a_row() {
    let (phone, host) = devices();
    let (phone, host) = (phone.get().unwrap(), host.get().unwrap());
    let request = begin(&phone, PHONE_ROW, HOST, "Desk", "").unwrap();

    let mut damaged = copy(&request);
    damaged.attachments.as_mut().unwrap()[0].data = "not base64!".into();
    let mut large = copy(&request);
    large.attachments.as_mut().unwrap()[0].data = "A".repeat(MAX_ATTACHMENT_BYTES * 4 / 3 + 8);
    let mut stranger = copy(&request);
    stranger.account_email = "nobody@example.test".into();

    for bad in [damaged, large, stranger] {
        let error = accept(&host, bad).unwrap_err().to_string();
        assert!(error.contains(REFUSED), "{error}");
    }
    assert_eq!(host_rows(&host), 0);
}
