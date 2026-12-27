use super::*;
use base64::Engine;
use std::io::{BufRead, BufReader, Write};
use std::sync::Arc;
use std::time::Duration;

const NOW: &str = "2026-09-05T12:00:00Z";
const CERT: &[u8] =
    include_bytes!("../../../ferryx-mail-core/src/imap_review_fixtures/localhost.der");
const KEY: &[u8] =
    include_bytes!("../../../ferryx-mail-core/src/imap_review_fixtures/localhost-key.der");

struct Fixture {
    ctx: Option<crate::state::AppCtx>,
    path: String,
}
impl Fixture {
    fn new() -> Self {
        let pool = crate::test_support::pool_with_seeded_data();
        let path = pool.get().unwrap().path().unwrap().to_owned();
        Self {
            ctx: Some(crate::test_support::ctx(pool)),
            path,
        }
    }
    fn ctx(&self) -> &crate::state::AppCtx {
        self.ctx.as_ref().unwrap()
    }
    fn seed(&self, id: &str, time: &str) {
        self.ctx().pool.get().unwrap().execute(
            "INSERT INTO send_later(id,account_id,to_addresses,cc_addresses,bcc_addresses,subject,body_text,body_html,read_receipt,attachments_json,in_reply_to,email_references,scheduled_at)
             VALUES (?1,'acc1','[\"to@example.test\"]','[\"cc@example.test\"]','[\"hidden@example.test\"]','subject','text','<b>html</b>',1,'[{\"filename\":\"note.txt\",\"mime_type\":\"text/plain\",\"data\":\"aGVsbG8=\"}]','<parent@example.test>','<root@example.test>',?2)",
            params![id,time]).unwrap();
    }
    fn state(&self, id: &str) -> (String, i64, Option<String>) {
        self.ctx()
            .pool
            .get()
            .unwrap()
            .query_row(
                "SELECT status,retry_count,last_error FROM send_later WHERE id=?1",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap()
    }
    fn tick(&self) {
        crate::runtime::runtime()
            .unwrap()
            .block_on(crate::ffi::organize_api::run_scheduler_once(
                self.ctx(),
                chrono::DateTime::parse_from_rfc3339(NOW)
                    .unwrap()
                    .with_timezone(&chrono::Utc),
            ))
            .unwrap();
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        drop(self.ctx.take());
        for suffix in ["", "-wal", "-shm", "-journal"] {
            if let Err(e) = std::fs::remove_file(format!("{}{suffix}", self.path)) {
                if e.kind() != std::io::ErrorKind::NotFound {
                    eprintln!("fixture cleanup: {e}");
                }
            }
        }
    }
}

fn isolated(name: &str) -> bool {
    if std::env::var("MAHO_SCHEDULER_CASE").as_deref() == Ok(name) {
        return false;
    }
    let path = std::env::temp_dir().join(format!("scheduler-{}.pem", uuid::Uuid::new_v4()));
    let mut pem = String::from("-----BEGIN CERTIFICATE-----\n");
    for chunk in base64::engine::general_purpose::STANDARD
        .encode(CERT)
        .as_bytes()
        .chunks(64)
    {
        pem.push_str(std::str::from_utf8(chunk).unwrap());
        pem.push('\n');
    }
    pem.push_str("-----END CERTIFICATE-----\n");
    std::fs::write(&path, pem).unwrap();
    let output = crate::runtime::runtime().unwrap().block_on(async {
        let mut cmd = tokio::process::Command::new(std::env::current_exe().unwrap());
        cmd.args([
            "--exact",
            &format!("ffi::organize_api::scheduler_delivery::tests::{name}"),
            "--nocapture",
        ])
        .env("MAHO_SCHEDULER_CASE", name)
        .env("SSL_CERT_FILE", &path)
        .env_remove("SSL_CERT_DIR")
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
        tokio::time::timeout(Duration::from_secs(40), cmd.output())
            .await
            .unwrap()
            .unwrap()
    });
    std::fs::remove_file(path).unwrap();
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    true
}

/// `confirm`: the row is a phone's, delivered by the explicit send instead of a tick.
fn smtp_case(name: &str, response: Option<&'static [u8]>, expected: &str, confirm: bool) {
    if isolated(name) {
        return;
    }
    let f = Fixture::new();
    f.seed("due", "2026-09-05T13:00:00+02:00");
    if confirm {
        set_confirm(&f, "due");
    }
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let conn = f.ctx().pool.get().unwrap();
    conn.execute("UPDATE accounts SET smtp_host='localhost',smtp_port=?1,smtp_encryption='Tls' WHERE id='acc1'", [listener.local_addr().unwrap().port()]).unwrap();
    crate::credentials::store_encrypted_credential(
        &conn,
        &f.ctx().credential_key,
        "acc1",
        "password",
        "fixture",
    )
    .unwrap();
    // The pool is one shared connection: release it before the scheduler needs it.
    drop(conn);
    listener.set_nonblocking(true).unwrap();
    let rt = crate::runtime::runtime().unwrap();
    // Subscribe before triggering the tick. At DATA, no completion may yet be durable.
    let (at_data, reached_data) = tokio::sync::oneshot::channel();
    let (release, released) = std::sync::mpsc::channel();
    let server = rt.spawn(async move {
        let listener = tokio::net::TcpListener::from_std(listener).unwrap();
        let (socket, _) = tokio::time::timeout(Duration::from_secs(10), listener.accept())
            .await
            .unwrap()
            .unwrap();
        let socket = socket.into_std().unwrap();
        socket.set_nonblocking(false).unwrap();
        tokio::task::spawn_blocking(move || {
            socket
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            socket
                .set_write_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let config = rustls::ServerConfig::builder_with_provider(Arc::new(
                rustls::crypto::ring::default_provider(),
            ))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(
                vec![rustls::pki_types::CertificateDer::from(CERT.to_vec())],
                rustls::pki_types::PrivatePkcs8KeyDer::from(KEY.to_vec()).into(),
            )
            .unwrap();
            let mut wire = BufReader::new(rustls::StreamOwned::new(
                rustls::ServerConnection::new(Arc::new(config)).unwrap(),
                socket,
            ));
            fn line(w: &mut impl BufRead) -> String {
                let mut s = String::new();
                assert!(w.read_line(&mut s).unwrap() > 0);
                assert!(s.len() < 8193);
                s
            }
            fn reply(
                w: &mut BufReader<
                    rustls::StreamOwned<rustls::ServerConnection, std::net::TcpStream>,
                >,
                s: &[u8],
            ) {
                w.get_mut().write_all(s).unwrap();
                w.get_mut().flush().unwrap();
            }
            reply(&mut wire, b"220 localhost ESMTP\r\n");
            assert!(line(&mut wire).starts_with("EHLO "));
            reply(&mut wire, b"250-localhost\r\n250 AUTH PLAIN\r\n");
            assert!(line(&mut wire).starts_with("AUTH PLAIN "));
            reply(&mut wire, b"235 Authenticated\r\n");
            assert_eq!(line(&mut wire), "MAIL FROM:<user@example.com>\r\n");
            reply(&mut wire, b"250 Sender\r\n");
            let mut recipients = Vec::new();
            for _ in 0..3 {
                recipients.push(line(&mut wire));
                reply(&mut wire, b"250 Recipient\r\n");
            }
            assert_eq!(line(&mut wire), "DATA\r\n");
            reply(&mut wire, b"354 Message\r\n");
            let mut data = String::new();
            let mut ended = false;
            for _ in 0..2048 {
                let s = line(&mut wire);
                if s == ".\r\n" {
                    ended = true;
                    break;
                }
                data.push_str(s.strip_prefix('.').unwrap_or(&s));
            }
            assert!(ended);
            at_data.send(()).unwrap();
            released.recv_timeout(Duration::from_secs(10)).unwrap();
            if let Some(response) = response {
                reply(&mut wire, response);
                assert_eq!(line(&mut wire), "QUIT\r\n");
                reply(&mut wire, b"221 Bye\r\n");
            } else {
                wire.get_ref()
                    .sock
                    .shutdown(std::net::Shutdown::Both)
                    .unwrap();
            }
            (recipients, data)
        })
        .await
        .unwrap()
    });
    let transcript = rt.block_on(async {
        let delivery = async {
            if confirm {
                assert!(send_confirmed(f.ctx(), "due").await?);
                Ok::<(), crate::error::MailFfiError>(())
            } else {
                crate::ffi::organize_api::run_scheduler_once(f.ctx(), clock()).await
            }
        };
        let check = async {
            tokio::time::timeout(Duration::from_secs(15), reached_data)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(f.state("due"), ("sending".into(), 1, None));
            assert!(
                claim(&f.ctx().pool.get().unwrap(), NOW).unwrap().is_none(),
                "live attempt cannot be claimed again"
            );
            assert!(
                claim_confirmed(&f.ctx().pool.get().unwrap(), "due")
                    .unwrap()
                    .is_none(),
                "a second tap cannot claim it either"
            );
            assert!(
                futures::FutureExt::now_or_never(crate::sync::flushes_settled()).is_none(),
                "a suspending host waits for a scheduled delivery"
            );
            release.send(()).unwrap();
        };
        let (result, ()) = tokio::join!(delivery, check);
        result.unwrap();
        tokio::time::timeout(Duration::from_secs(15), server)
            .await
            .unwrap()
            .unwrap()
    });
    let state = f.state("due");
    assert_eq!(state.0, expected);
    assert_eq!(state.1, 1);
    assert_eq!(state.2.is_some(), expected != "sent");
    f.tick();
    assert!(!rt.block_on(send_confirmed(f.ctx(), "due")).unwrap());
    assert_eq!(f.state("due"), state);
    let mut recipients = transcript.0;
    recipients.sort();
    assert_eq!(
        recipients,
        [
            "RCPT TO:<cc@example.test>\r\n",
            "RCPT TO:<hidden@example.test>\r\n",
            "RCPT TO:<to@example.test>\r\n"
        ]
    );
    let parsed = mail_parser::MessageParser::default()
        .parse(transcript.1.as_bytes())
        .unwrap();
    assert_eq!(parsed.subject(), Some("subject"));
    assert!(parsed.bcc().is_none());
    assert_eq!(parsed.body_text(0).as_deref(), Some("text"));
    assert_eq!(parsed.body_html(0).as_deref(), Some("<b>html</b>"));
    assert_eq!(parsed.attachment_count(), 1);
    assert_eq!(parsed.attachment(0).unwrap().contents(), b"hello");
    assert!(transcript.1.contains("In-Reply-To: <parent@example.test>"));
    assert!(transcript.1.contains("References: <root@example.test>"));
    assert!(transcript
        .1
        .contains("Disposition-Notification-To: user@example.com"));
}

#[test]
fn scheduler_accepted_complete() {
    smtp_case(
        "scheduler_accepted_complete",
        Some(b"250 Accepted\r\n"),
        "sent",
        false,
    );
}
#[test]
fn scheduler_uncertain_no_retry() {
    smtp_case("scheduler_uncertain_no_retry", None, "uncertain", false);
}
#[test]
fn scheduler_failure_retained() {
    smtp_case(
        "scheduler_failure_retained",
        Some(b"554 Rejected\r\n"),
        "failed",
        false,
    );
}

#[test]
fn review_scheduler_expired_oauth_records_failure_without_killing_task() {
    let name = "review_scheduler_expired_oauth_records_failure_without_killing_task";
    if isolated(name) {
        return;
    }
    // This isolated process cannot contact a provider; the proxy fails locally.
    std::env::set_var("HTTPS_PROXY", "http://127.0.0.1:0");
    std::env::set_var("NO_PROXY", "");
    let f = Fixture::new();
    f.seed("expired", NOW);
    f.ctx()
        .pool
        .get()
        .unwrap()
        .execute_batch(
            "UPDATE accounts SET auth_type='oauth2_gmail', oauth2_client_id='fixture',
         oauth2_refresh_token='fixture', oauth2_access_token=NULL,
         oauth2_expires_at='2000-01-01T00:00:00Z' WHERE id='acc1';",
        )
        .unwrap();
    let rt = crate::runtime::runtime().unwrap();
    let ctx = crate::test_support::ctx_arc(f.ctx().pool.clone());
    let outcome = rt.block_on(async { tokio::spawn(async move { run(&ctx, NOW).await }).await });
    assert!(
        outcome.is_ok(),
        "expired OAuth panicked the scheduler task: {outcome:?}"
    );
    outcome.unwrap().unwrap();
    // An OAuth refresh failure happens before anything was sent: the row goes back to the
    // queue with a backoff instead of failing for good.
    let state = f.state("expired");
    assert_eq!(state.0, "pending");
    assert_eq!(state.1, 1);
    assert!(state.2.is_some());
    let next: String = f
        .ctx()
        .pool
        .get()
        .unwrap()
        .query_row(
            "SELECT scheduled_at FROM send_later WHERE id='expired'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let next = chrono::DateTime::parse_from_rfc3339(&next).unwrap();
    let now = chrono::DateTime::parse_from_rfc3339(NOW).unwrap();
    assert_eq!((next - now).num_seconds(), RETRY_BASE_SECS);
}

#[test]
fn scheduler_atomic_claim() {
    let f = Fixture::new();
    f.seed("due", "2026-09-05T12:00:00Z");
    f.seed("future", "2026-09-05T12:00:00.750Z");
    f.seed("invalid", "bad timestamp");
    let barrier = Arc::new(std::sync::Barrier::new(2));
    let pool = f.ctx().pool.clone();
    let other = barrier.clone();
    // The pool is one shared connection, so each side takes it only after the barrier and the
    // two claims race for it; exactly one may win the due row.
    let worker = std::thread::spawn(move || {
        other.wait();
        claim(&pool.get().unwrap(), NOW).unwrap()
    });
    barrier.wait();
    let first = claim(&f.ctx().pool.get().unwrap(), NOW).unwrap();
    let second = worker.join().unwrap();
    assert_eq!(
        usize::from(first.is_some()) + usize::from(second.is_some()),
        1
    );
    assert_eq!(f.state("due"), ("sending".into(), 1, None));
    f.tick();
    assert_eq!(f.state("due"), ("sending".into(), 1, None));
    assert_eq!(f.state("future"), ("pending".into(), 0, None));
    assert_eq!(f.state("invalid"), ("pending".into(), 0, None));
}

fn clock() -> chrono::DateTime<chrono::Utc> {
    chrono::DateTime::parse_from_rfc3339(NOW)
        .unwrap()
        .with_timezone(&chrono::Utc)
}

fn set_status(f: &Fixture, id: &str, status: &str) {
    f.ctx()
        .pool
        .get()
        .unwrap()
        .execute(
            "UPDATE send_later SET status=?2 WHERE id=?1",
            params![id, status],
        )
        .unwrap();
}

#[test]
fn presend_errors_retry_and_everything_else_does_not() {
    use ferryx_mail_core::error::AppError;
    let retry = |e: MailFfiError| matches!(outcome_of(Err(e)), Outcome::Retry(_));
    assert!(retry(MailFfiError::Core(AppError::Network(
        "refused".into()
    ))));
    assert!(retry(MailFfiError::Core(AppError::Server("500".into()))));
    assert!(retry(MailFfiError::Core(AppError::Auth("535".into()))));
    assert!(retry(MailFfiError::OAuth2Refresh(
        "request: timeout".into()
    )));
    assert!(retry(MailFfiError::MissingCredentials("acc1".into())));
    assert!(matches!(
        outcome_of(Err(MailFfiError::Core(AppError::Validation("554".into())))),
        Outcome::Failed(_)
    ));
    assert!(matches!(
        outcome_of(Err(MailFfiError::CredentialDecrypt("tag".into()))),
        Outcome::Failed(_)
    ));
    assert!(matches!(
        outcome_of(Err(MailFfiError::Core(AppError::DeliveryUncertain(
            "eof".into()
        )))),
        Outcome::Uncertain(_)
    ));
    assert_eq!(outcome_of(Ok(())), Outcome::Sent);
}

#[test]
fn backoff_doubles_and_is_capped() {
    assert_eq!(backoff_secs(1), RETRY_BASE_SECS);
    assert_eq!(backoff_secs(2), RETRY_BASE_SECS * 2);
    assert_eq!(backoff_secs(3), RETRY_BASE_SECS * 4);
    assert_eq!(backoff_secs(40), RETRY_MAX_SECS);
    assert_eq!(backoff_secs(0), RETRY_BASE_SECS);
}

#[test]
fn presend_failures_go_back_to_pending_until_the_cap() {
    let f = Fixture::new();
    f.seed("due", NOW);
    let conn = f.ctx().pool.get().unwrap();
    let mut now = clock();
    for attempt in 1..MAX_PRESEND_ATTEMPTS {
        assert_eq!(
            claim(&conn, &now.to_rfc3339()).unwrap().as_deref(),
            Some("due")
        );
        let row = record(
            &conn,
            "due",
            &Outcome::Retry("Network error: refused".into()),
            now,
        )
        .unwrap();
        assert_eq!(row, Some(("pending".to_string(), "acc1".to_string())));
        let (status, count, error, at): (String, i64, Option<String>, String) = conn
            .query_row(
                "SELECT status,retry_count,last_error,scheduled_at FROM send_later WHERE id='due'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .unwrap();
        assert_eq!((status.as_str(), count), ("pending", attempt));
        assert_eq!(error.as_deref(), Some("Network error: refused"));
        let at = chrono::DateTime::parse_from_rfc3339(&at).unwrap();
        assert_eq!(
            (at.with_timezone(&chrono::Utc) - now).num_seconds(),
            backoff_secs(attempt)
        );
        // Not due before the backoff has passed.
        assert!(claim(&conn, &now.to_rfc3339()).unwrap().is_none());
        now = at.with_timezone(&chrono::Utc);
    }
    assert!(claim(&conn, &now.to_rfc3339()).unwrap().is_some());
    let row = record(
        &conn,
        "due",
        &Outcome::Retry("Network error: refused".into()),
        now,
    )
    .unwrap();
    assert_eq!(row, Some(("failed".to_string(), "acc1".to_string())));
    drop(conn);
    let state = f.state("due");
    assert_eq!(state.0, "failed");
    assert_eq!(state.1, MAX_PRESEND_ATTEMPTS);
    assert!(state.2.unwrap().contains("gave up"));
}

#[test]
fn an_outcome_for_a_row_that_is_no_longer_sending_is_dropped() {
    let f = Fixture::new();
    f.seed("gone", NOW);
    set_status(&f, "gone", "cancelled");
    let conn = f.ctx().pool.get().unwrap();
    assert_eq!(
        record(&conn, "gone", &Outcome::Sent, clock()).unwrap(),
        None
    );
    assert_eq!(
        record(&conn, "gone", &Outcome::Retry("x".into()), clock()).unwrap(),
        None
    );
}

#[test]
fn the_list_shows_rows_that_need_attention_and_marks_stuck_ones() {
    let f = Fixture::new();
    for (id, status) in [
        ("p", "pending"),
        ("live-list", "sending"),
        ("stuck", "sending"),
        ("f", "failed"),
        ("u", "uncertain"),
        ("s", "sent"),
        ("c", "cancelled"),
    ] {
        f.seed(id, NOW);
        set_status(&f, id, status);
    }
    in_flight().insert("live-list".to_string());
    let conn = f.ctx().pool.get().unwrap();
    let rows = crate::ffi::organize_api::list_scheduled_sends(&conn, Some("acc1")).unwrap();
    in_flight().remove("live-list");
    let mut seen: Vec<_> = rows
        .iter()
        .map(|r| (r.id.as_str(), r.status.as_str(), r.stuck))
        .collect();
    seen.sort();
    assert_eq!(
        seen,
        [
            ("f", "failed", false),
            ("live-list", "sending", false),
            ("p", "pending", false),
            ("stuck", "sending", true),
            ("u", "uncertain", false),
        ]
    );
    assert!(
        crate::ffi::organize_api::list_scheduled_sends(&conn, Some("acc2"))
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        crate::ffi::organize_api::list_scheduled_sends(&conn, None)
            .unwrap()
            .len(),
        5
    );
}

#[test]
fn cancel_and_retry_respect_a_live_attempt() {
    use crate::ffi::organize_api::{cancel_scheduled_send, retry_scheduled_send};
    let f = Fixture::new();
    for (id, status) in [
        ("p", "pending"),
        ("live-cancel", "sending"),
        ("stuck", "sending"),
        ("f", "failed"),
        ("u", "uncertain"),
        ("s", "sent"),
    ] {
        f.seed(id, "2026-09-05T13:00:00Z");
        set_status(&f, id, status);
    }
    in_flight().insert("live-cancel".to_string());
    let conn = f.ctx().pool.get().unwrap();

    let live = cancel_scheduled_send(&conn, "live-cancel").unwrap();
    assert!(!live.changed);
    assert_eq!(live.status.as_deref(), Some("sending"));
    assert!(
        !retry_scheduled_send(&conn, "live-cancel", clock())
            .unwrap()
            .changed
    );
    in_flight().remove("live-cancel");

    assert!(!retry_scheduled_send(&conn, "p", clock()).unwrap().changed);
    assert!(!retry_scheduled_send(&conn, "s", clock()).unwrap().changed);
    assert!(!cancel_scheduled_send(&conn, "s").unwrap().changed);
    assert_eq!(
        cancel_scheduled_send(&conn, "missing").unwrap().status,
        None
    );

    conn.execute(
        "UPDATE send_later SET retry_count=5, last_error='boom' WHERE id IN ('f','u','stuck')",
        [],
    )
    .unwrap();
    for id in ["f", "u", "stuck"] {
        let change = retry_scheduled_send(&conn, id, clock()).unwrap();
        assert!(change.changed, "{id}");
        assert_eq!(change.status.as_deref(), Some("pending"));
    }
    drop(conn);
    assert_eq!(f.state("f"), ("pending".into(), 0, None));

    let conn = f.ctx().pool.get().unwrap();
    let cancelled = cancel_scheduled_send(&conn, "p").unwrap();
    assert!(cancelled.changed);
    assert_eq!(cancelled.cancelled, Some(true));
    assert_eq!(cancelled.status.as_deref(), Some("cancelled"));
    // Retried rows are due now and claimable again.
    assert!(claim(&conn, NOW).unwrap().is_some());
}

#[test]
fn snooze_and_reminder_wake_ups_clear_due_rows_only() {
    let f = Fixture::new();
    f.ctx()
        .pool
        .get()
        .unwrap()
        .execute_batch(
            "UPDATE emails SET snoozed_until='2026-09-05T11:00:00Z', reminder_at='2026-09-05T13:00:00Z' WHERE id='em1';
             UPDATE emails SET snoozed_until='2026-09-05T13:00:00Z', reminder_at='2026-09-05T11:59:59Z' WHERE id='em2';",
        )
        .unwrap();
    f.tick();
    let conn = f.ctx().pool.get().unwrap();
    let row = |id: &str| -> (Option<String>, Option<String>) {
        conn.query_row(
            "SELECT snoozed_until, reminder_at FROM emails WHERE id=?1",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap()
    };
    assert_eq!(row("em1"), (None, Some("2026-09-05T13:00:00Z".into())));
    assert_eq!(row("em2"), (Some("2026-09-05T13:00:00Z".into()), None));
}

#[test]
fn scheduler_event_payload_names_the_item() {
    let payload: serde_json::Value = serde_json::from_str(
        &crate::ffi::organize_api::scheduler_event_payload("item", Some("em1"), None),
    )
    .unwrap();
    assert_eq!(
        payload,
        serde_json::json!({"itemId": "item", "emailId": "em1", "error": null})
    );
}

#[test]
fn scheduler_start_is_one_loop_and_a_ui_stop_cannot_end_the_daemon_loop() {
    use crate::ffi::organize_api::{ensure_scheduler, start_scheduler, stop_scheduler};
    let f = Fixture::new();
    let ctx = crate::test_support::ctx_arc(f.ctx().pool.clone());
    let first = ensure_scheduler(std::sync::Arc::clone(&ctx), false).unwrap();
    let again = ensure_scheduler(std::sync::Arc::clone(&ctx), false).unwrap();
    // Another test of this binary may already have spawned the loop; either way a second
    // start never adds one.
    assert!(
        !again,
        "a second start must not spawn another loop (first spawned: {first})"
    );
    assert!(!start_scheduler(std::sync::Arc::clone(&ctx)));
    assert!(
        !stop_scheduler(),
        "a UI stop must not end the daemon-owned loop"
    );
    assert!(!ensure_scheduler(ctx, false).unwrap());
}

/// Contract C5: the UI's undo-send hands a short-delay send to `ScheduleSend` and takes it
/// back with `CancelScheduledSend`.
#[test]
fn undo_send_schedule_is_short_and_cancellable() {
    let _guard = crate::test_support::global_ctx_guard();
    let f = Fixture::new();
    crate::state::set_ctx(crate::test_support::ctx_arc(f.ctx().pool.clone())).unwrap();
    let rt = crate::runtime::runtime().unwrap();
    // acc2 has no usable token, so the immediate attempt of a due send fails before any
    // network I/O.
    let request = |account: &str, at: chrono::DateTime<chrono::Utc>| {
        serde_json::json!([serde_json::json!({
            "account_id": account,
            "to": ["to@example.test"],
            "subject": "undo me",
            "body_text": "text",
            "scheduled_at": at.to_rfc3339(),
        })
        .to_string()])
    };
    let now = chrono::Utc::now();
    let scheduled = rt.block_on(crate::dispatch::dispatch(
        "ScheduleSend",
        request("acc1", now + chrono::Duration::seconds(30)),
    ));
    let late_but_close = rt.block_on(crate::dispatch::dispatch(
        "ScheduleSend",
        request("acc2", now - chrono::Duration::seconds(1)),
    ));
    let too_old = rt.block_on(crate::dispatch::dispatch(
        "ScheduleSend",
        request("acc2", now - chrono::Duration::seconds(120)),
    ));
    let scheduled = scheduled.unwrap();
    let id = scheduled["id"].as_str().unwrap().to_string();
    assert_eq!(scheduled["status"], "pending");
    assert_eq!(scheduled["stuck"], false);
    let cancelled = rt
        .block_on(crate::dispatch::dispatch(
            "CancelScheduledSend",
            serde_json::json!([id]),
        ))
        .unwrap();
    let listed = rt
        .block_on(crate::dispatch::dispatch(
            "ListScheduledSends",
            serde_json::json!(["acc1"]),
        ))
        .unwrap();
    crate::state::clear_ctx_for_test();
    assert_eq!(cancelled["changed"], true);
    assert_eq!(cancelled["cancelled"], true);
    assert_eq!(cancelled["status"], "cancelled");
    assert!(listed
        .as_array()
        .unwrap()
        .iter()
        .all(|item| item["id"].as_str() != Some(id.as_str())));
    assert!(
        late_but_close.is_ok(),
        "a moment-late undo send is due now: {late_but_close:?}"
    );
    assert!(too_old.is_err());
}

fn set_confirm(f: &Fixture, id: &str) {
    f.ctx()
        .pool
        .get()
        .unwrap()
        .execute("UPDATE send_later SET mode='confirm' WHERE id=?1", [id])
        .unwrap();
}

fn due_time(f: &Fixture, id: &str) -> String {
    f.ctx()
        .pool
        .get()
        .unwrap()
        .query_row(
            "SELECT scheduled_at FROM send_later WHERE id=?1",
            [id],
            |r| r.get(0),
        )
        .unwrap()
}

#[test]
fn confirmed_row_is_sent_once_by_the_explicit_send() {
    smtp_case(
        "confirmed_row_is_sent_once_by_the_explicit_send",
        Some(b"250 Accepted\r\n"),
        "sent",
        true,
    );
}

#[test]
fn confirmed_row_that_lost_the_connection_after_data_stays_uncertain() {
    smtp_case(
        "confirmed_row_that_lost_the_connection_after_data_stays_uncertain",
        None,
        "uncertain",
        true,
    );
}

/// The claim is the one query of the foreground start, the tick and every wake timer.
#[test]
fn an_overdue_confirm_row_is_never_claimed_by_the_scheduler() {
    let f = Fixture::new();
    f.seed("ask", "2026-09-05T11:00:00Z");
    set_confirm(&f, "ask");
    f.tick();
    assert_eq!(f.state("ask"), ("pending".into(), 0, None));
    // Another message's undo timer runs the same claim: it takes only its own kind.
    f.seed("undo", NOW);
    let conn = f.ctx().pool.get().unwrap();
    assert_eq!(claim(&conn, NOW).unwrap().as_deref(), Some("undo"));
    assert_eq!(claim(&conn, NOW).unwrap(), None);
    assert_eq!(claim_confirmed(&conn, "undo").unwrap(), None);
}

#[test]
fn a_failed_explicit_send_keeps_the_due_time_so_the_user_is_asked_again() {
    let f = Fixture::new();
    f.seed("ask", "2026-09-05T11:00:00Z");
    set_confirm(&f, "ask");
    let conn = f.ctx().pool.get().unwrap();
    assert!(claim_confirmed(&conn, "ask").unwrap().is_some());
    record(&conn, "ask", &Outcome::Retry("offline".into()), clock()).unwrap();
    drop(conn);
    assert_eq!(
        f.state("ask"),
        ("pending".into(), 1, Some("offline".into()))
    );
    assert_eq!(due_time(&f, "ask"), "2026-09-05T11:00:00Z");
}

#[test]
fn reschedule_and_cancel_only_touch_a_row_that_has_not_been_claimed() {
    use crate::ffi::organize_api::{cancel_scheduled_send, reschedule_scheduled_send};
    let f = Fixture::new();
    f.seed("ask", "2026-09-05T11:00:00Z");
    set_confirm(&f, "ask");
    let later = (chrono::Utc::now() + chrono::Duration::hours(1)).to_rfc3339();
    let conn = f.ctx().pool.get().unwrap();
    assert!(
        reschedule_scheduled_send(&conn, "ask", &later)
            .unwrap()
            .changed
    );
    assert!(reschedule_scheduled_send(&conn, "ask", "2001-01-01T00:00:00Z").is_err());
    assert!(cancel_scheduled_send(&conn, "ask").unwrap().changed);
    assert!(
        !reschedule_scheduled_send(&conn, "ask", &later)
            .unwrap()
            .changed
    );
    assert_eq!(claim_confirmed(&conn, "ask").unwrap(), None);
    drop(conn);
    assert_eq!(due_time(&f, "ask"), later);
}

#[test]
fn a_request_without_a_mode_is_sent_by_the_scheduler() {
    use crate::ffi::organize_api::{SendLaterRequest, SendMode};
    let request = |extra: &str| {
        serde_json::from_str::<SendLaterRequest>(&format!(
            r#"{{"account_id":"a","to":[],"subject":"s","scheduled_at":"x"{extra}}}"#
        ))
        .unwrap()
        .mode
    };
    assert_eq!(request(""), SendMode::Auto);
    assert_eq!(request(r#","mode":"confirm""#), SendMode::Confirm);
}

#[test]
fn a_scheduled_mail_without_attachments_can_be_read_back() {
    let f = Fixture::new();
    let conn = f.ctx().pool.get().unwrap();
    let plain = serde_json::from_value(serde_json::json!({
        "account_id": "acc1",
        "to": ["to@example.test"],
        "subject": "plain",
        "scheduled_at": NOW,
    }))
    .unwrap();
    let id = super::super::insert_scheduled(&conn, &plain, true)
        .unwrap()
        .id;
    let stored: Option<String> = conn
        .query_row(
            "SELECT attachments_json FROM send_later WHERE id=?1",
            [&id],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(stored, None);
    assert!(request(&conn, &id).unwrap().attachments.is_none());

    // What earlier versions stored.
    conn.execute(
        "UPDATE send_later SET attachments_json='null' WHERE id=?1",
        [&id],
    )
    .unwrap();
    assert!(request(&conn, &id).unwrap().attachments.is_none());
}
