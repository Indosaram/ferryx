//! Two devices of one owner against the real account service.

use std::path::Path;
use std::sync::Arc;

use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine as _;
use ferryx_account::service::{router, AccountState};
use ferryx_account::store::{random_token, token_hash, SessionRecord, UserRecord};
use ferryx_mail_proto::sync::{MailSyncBatch, MailSyncWrite, MAIL_SYNC_KEY_HEADER};
use rusqlite::params;

use super::journal::{self, Stamp};
use super::*;
use crate::test_support::{ctx_arc, pool_with_seeded_data};

struct Service {
    dir: tempfile::TempDir,
    url: String,
    token: String,
    server: tokio::task::JoinHandle<()>,
}

impl Drop for Service {
    fn drop(&mut self) {
        self.server.abort();
    }
}

/// A write another device gets in just before this device's first one.
type Rival = Arc<std::sync::Mutex<Option<(String, MailSyncBatch)>>>;

async fn service() -> Service {
    service_with(Rival::default()).await
}

async fn service_with(rival: Rival) -> Service {
    let dir = tempfile::tempdir().expect("account dir");
    let mailer = Arc::new(ferryx_account::mailer::FileMailer::with_dir(
        dir.path().join("outbox"),
    ));
    let state = Arc::new(AccountState::new(dir.path(), "https://relay.test", mailer));
    let token = random_token();
    let expires_at = chrono::Utc::now().timestamp() as u64 + 3600;
    state
        .mutate(|store| {
            store.users.insert(
                "owner".into(),
                UserRecord {
                    user_id: "owner".into(),
                    email: "owner@test.local".into(),
                    created_at: 1,
                },
            );
            store.sessions.insert(
                token_hash(&token),
                SessionRecord {
                    user_id: "owner".into(),
                    expires_at,
                },
            );
            Ok(())
        })
        .expect("session");
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("listener");
    let url = format!("http://{}", listener.local_addr().expect("address"));
    let records = format!("{url}/api/account/v1/mail-sync/records");
    let bearer = token.clone();
    let app = router(state).layer(axum::middleware::from_fn(
        move |request: axum::extract::Request, next: axum::middleware::Next| {
            let writes = request.method() == axum::http::Method::POST
                && request.uri().path().ends_with("/mail-sync/records");
            let queued = writes
                .then(|| rival.lock().expect("rival").take())
                .flatten();
            let (records, bearer) = (records.clone(), bearer.clone());
            async move {
                if let Some((key_id, batch)) = queued {
                    let written = reqwest::Client::new()
                        .post(records)
                        .bearer_auth(bearer)
                        .header(MAIL_SYNC_KEY_HEADER, key_id)
                        .json(&batch)
                        .send()
                        .await
                        .expect("rival write");
                    assert!(written.status().is_success());
                }
                next.run(request).await
            }
        },
    ));
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.expect("serve");
    });
    Service {
        dir,
        url,
        token,
        server,
    }
}

/// A signed-in device with its own copy of the same mail.
async fn device(service: &Service) -> Arc<AppCtx> {
    let ctx = ctx_arc(pool_with_seeded_data());
    configure(&ctx, &service.url, &service.token)
        .await
        .expect("signed in");
    ctx
}

/// The owner's first and second device, both joined.
async fn pair(service: &Service) -> (Arc<AppCtx>, Arc<AppCtx>) {
    let first = device(service).await;
    create(&first).await.expect("key");
    let second = device(service).await;
    let code = recovery(&first).await.expect("recovery").code;
    join(&second, &code).await.expect("join");
    (first, second)
}

fn with<T>(ctx: &AppCtx, work: impl FnOnce(&rusqlite::Connection) -> T) -> T {
    let conn = ctx.pool.get().expect("connection");
    work(&conn)
}

fn save_template(ctx: &AppCtx, id: &str, body: &str) {
    with(ctx, |conn| {
        conn.execute(
            "INSERT INTO email_templates (id, name, subject, body_html)
             VALUES (?1, 'fixture', 'FIXTURE-SUBJECT', ?2)
             ON CONFLICT(id) DO UPDATE SET body_html = excluded.body_html",
            params![id, body],
        )
        .expect("template");
        journal::template(conn, id, false, Stamp::Now).expect("journal");
    });
}

fn template_body(ctx: &AppCtx, id: &str) -> Option<String> {
    with(ctx, |conn| {
        conn.query_row(
            "SELECT body_html FROM email_templates WHERE id = ?1",
            [id],
            |row| row.get(0),
        )
        .ok()
    })
}

/// Pins when the pending changes happened, so the order does not depend on the clock.
fn changed_at(ctx: &AppCtx, at: i64) {
    with(ctx, |conn| {
        conn.execute("UPDATE mail_sync_journal SET updated_at = ?1", [at])
            .expect("journal time");
    });
}

#[test]
fn a_recovery_code_gives_back_the_key_and_refuses_a_typo() {
    let key = MailSyncKey::generate();
    let code = key.recovery_code();
    let read = MailSyncKey::from_recovery_code(&code.to_lowercase()).expect("code");
    assert_eq!(read.bytes(), key.bytes());
    let mut typo = code.clone();
    let last = typo.pop().expect("symbol");
    typo.push(if last == '0' { '8' } else { '0' });
    assert!(MailSyncKey::from_recovery_code(&typo).is_none_or(|other| other.bytes() != key.bytes()));
    assert!(MailSyncKey::from_recovery_code("not a code").is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_snooze_and_a_signature_change_appear_on_the_other_device() {
    let service = service().await;
    let (first, second) = pair(&service).await;
    let until = (chrono::Utc::now() + chrono::Duration::days(1)).to_rfc3339();
    with(&first, |conn| {
        conn.execute(
            "UPDATE emails SET snoozed_until = ?1 WHERE id = 'em1'",
            [&until],
        )
        .expect("snooze");
        journal::snooze(conn, "em1", Stamp::Now).expect("journal");
        conn.execute(
            "INSERT INTO signatures (id, account_id, name, body_text) VALUES ('s1', 'acc1', 'n', 'Kind regards')",
            [],
        )
        .expect("signature");
        journal::signature(conn, "s1", false, Stamp::Now).expect("journal");
    });
    sync(&first).await.expect("sent");
    sync(&second).await.expect("received");
    with(&second, |conn| {
        let snoozed: Option<String> = conn
            .query_row(
                "SELECT snoozed_until FROM emails WHERE id = 'em1'",
                [],
                |row| row.get(0),
            )
            .expect("email");
        assert_eq!(snoozed.as_deref(), Some(until.as_str()));
        let text: String = conn
            .query_row(
                "SELECT body_text FROM signatures WHERE id = 's1'",
                [],
                |row| row.get(0),
            )
            .expect("signature");
        assert_eq!(text, "Kind regards");
    });
}

#[tokio::test(flavor = "multi_thread")]
async fn offline_edits_keep_the_latest_and_a_deletion_reaches_the_other_device() {
    let service = service().await;
    let (first, second) = pair(&service).await;
    save_template(&first, "t1", "older");
    changed_at(&first, 2_000_000_000_000);
    save_template(&second, "t1", "newer");
    changed_at(&second, 2_000_000_000_001);
    // The older edit is sent last and still loses.
    sync(&second).await.expect("newer");
    sync(&first).await.expect("older");
    sync(&second).await.expect("settled");
    assert_eq!(template_body(&first, "t1").as_deref(), Some("newer"));
    assert_eq!(template_body(&second, "t1").as_deref(), Some("newer"));

    with(&first, |conn| {
        journal::template(conn, "t1", true, Stamp::Now).expect("journal");
        conn.execute("DELETE FROM email_templates WHERE id = 't1'", [])
            .expect("delete");
    });
    sync(&first).await.expect("sent");
    sync(&second).await.expect("received");
    assert_eq!(template_body(&second, "t1"), None);
}

#[tokio::test(flavor = "multi_thread")]
async fn only_one_of_two_devices_creates_the_key_and_a_wrong_code_changes_neither() {
    let service = service().await;
    let first = device(&service).await;
    let second = device(&service).await;
    save_template(&second, "mine", "second only");
    create(&first).await.expect("first");
    let lost = create(&second).await.expect_err("second");
    assert_eq!(lost.code, KEY_EXISTS);
    assert_eq!(
        status(&second).await.expect("status").state,
        State::NeedsKey
    );

    let wrong = MailSyncKey::generate().recovery_code();
    assert_eq!(
        join(&second, &wrong).await.expect_err("wrong").code,
        WRONG_KEY
    );
    assert_eq!(
        join(&second, "nonsense").await.expect_err("typo").code,
        BAD_RECOVERY_CODE
    );
    assert_eq!(
        status(&second).await.expect("status").state,
        State::NeedsKey
    );
    assert_eq!(status(&first).await.expect("status").state, State::On);
    assert_eq!(template_body(&first, "mine"), None);
    assert_eq!(
        template_body(&second, "mine").as_deref(),
        Some("second only")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_lost_key_is_replaced_by_a_reset_that_keeps_local_decisions() {
    let service = service().await;
    let (first, second) = pair(&service).await;
    save_template(&second, "kept", "still here");
    sync(&second).await.expect("sent");
    assert_eq!(reset(&first).await.expect("reset").state, State::NotSetUp);
    assert_eq!(sync(&second).await.expect_err("old key").code, KEY_CHANGED);
    assert_eq!(
        template_body(&second, "kept").as_deref(),
        Some("still here")
    );
    assert_eq!(create(&second).await.expect("new key").state, State::On);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_full_store_reports_the_quota() {
    let service = service().await;
    let first = device(&service).await;
    create(&first).await.expect("key");
    let body = "x".repeat(40 * 1024);
    for index in 0..250 {
        save_template(&first, &format!("big{index}"), &body);
    }
    assert_eq!(sync(&first).await.expect_err("full").code, QUOTA_EXCEEDED);
    assert_eq!(
        status(&first).await.expect("status").error.as_deref(),
        Some(QUOTA_EXCEEDED)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_write_refused_as_stale_is_pulled_merged_and_sent_again() {
    let rival = Rival::default();
    let service = service_with(Arc::clone(&rival)).await;
    let (first, second) = pair(&service).await;
    let code = recovery(&first).await.expect("recovery").code;
    let key = MailSyncKey::from_recovery_code(&code).expect("key");
    let id = key.record_id("template", "", "t1");
    let payload = serde_json::json!({
        "kind": "template", "account": "", "item": "t1", "updatedAt": 2_000_000_000_000_i64,
        "value": { "name": "fixture", "subject": "", "bodyHtml": "rival", "bodyText": "" },
    });
    let sealed = key.seal(&id, 1, &serde_json::to_vec(&payload).expect("payload"));
    *rival.lock().expect("rival") = Some((
        key.key_id(),
        MailSyncBatch {
            records: vec![MailSyncWrite {
                id,
                expected_version: 0,
                ciphertext: BASE64.encode(sealed),
                deleted: false,
            }],
        },
    ));
    save_template(&first, "t1", "mine");
    changed_at(&first, 2_000_000_000_001);
    sync(&first).await.expect("retried");
    assert!(
        rival.lock().expect("rival").is_none(),
        "the write was never contested"
    );
    sync(&second).await.expect("received");
    assert_eq!(template_body(&first, "t1").as_deref(), Some("mine"));
    assert_eq!(template_body(&second, "t1").as_deref(), Some("mine"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_record_too_large_to_sync_does_not_hold_back_the_others() {
    let service = service().await;
    let (first, second) = pair(&service).await;
    save_template(&first, "huge", &"x".repeat(70 * 1024));
    save_template(&first, "small", "fits");
    assert_eq!(
        sync(&first).await.expect_err("too large").code,
        RECORD_TOO_LARGE
    );
    sync(&second).await.expect("received");
    assert_eq!(template_body(&second, "small").as_deref(), Some("fits"));
    assert_eq!(template_body(&second, "huge"), None);
}

fn files(dir: &Path, found: &mut Vec<Vec<u8>>) {
    for entry in std::fs::read_dir(dir).expect("dir") {
        let path = entry.expect("entry").path();
        if path.is_dir() {
            files(&path, found);
        } else {
            found.push(std::fs::read(path).expect("file"));
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_server_database_holds_no_template_sender_or_subject() {
    let service = service().await;
    let (first, second) = pair(&service).await;
    save_template(&first, "t-scan", "FIXTURE-TEMPLATE-BODY");
    with(&first, |conn| {
        conn.execute(
            "INSERT INTO sender_screening (account_id, sender_email, status, first_seen_at, decided_at)
             VALUES ('acc1', 'blocked-sender@fixture.example', 'blocked',
                 '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
            [],
        )
        .expect("sender");
        journal::sender(conn, "acc1", "blocked-sender@fixture.example", Stamp::Now)
            .expect("journal");
    });
    sync(&first).await.expect("sent");
    sync(&second).await.expect("received");
    // The records did arrive, so the scan below is not of an empty store.
    assert_eq!(
        template_body(&second, "t-scan").as_deref(),
        Some("FIXTURE-TEMPLATE-BODY")
    );

    let mut stored = Vec::new();
    files(service.dir.path(), &mut stored);
    let code = recovery(&first).await.expect("recovery").code;
    for secret in [
        "FIXTURE-TEMPLATE-BODY",
        "FIXTURE-SUBJECT",
        "blocked-sender@fixture.example",
        "user@example.com",
        code.as_str(),
    ] {
        assert!(
            stored.iter().all(|bytes| !bytes
                .windows(secret.len())
                .any(|at| at == secret.as_bytes())),
            "the server stored {secret}"
        );
    }
}
