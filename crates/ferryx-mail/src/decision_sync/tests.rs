//! Two devices of one owner against the real account service.

use std::path::Path;
use std::sync::Arc;

use ferryx_account::service::{router, AccountState};
use ferryx_account::store::{random_token, token_hash, SessionRecord, UserRecord};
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

async fn service() -> Service {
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
    let app = router(state);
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
    assert!(MailSyncKey::from_recovery_code(&typo)
        .is_none_or(|other| other.bytes() != key.bytes()));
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
            .query_row("SELECT snoozed_until FROM emails WHERE id = 'em1'", [], |row| row.get(0))
            .expect("email");
        assert_eq!(snoozed.as_deref(), Some(until.as_str()));
        let text: String = conn
            .query_row("SELECT body_text FROM signatures WHERE id = 's1'", [], |row| row.get(0))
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
    assert_eq!(status(&second).await.expect("status").state, State::NeedsKey);

    let wrong = MailSyncKey::generate().recovery_code();
    assert_eq!(join(&second, &wrong).await.expect_err("wrong").code, WRONG_KEY);
    assert_eq!(
        join(&second, "nonsense").await.expect_err("typo").code,
        BAD_RECOVERY_CODE
    );
    assert_eq!(status(&second).await.expect("status").state, State::NeedsKey);
    assert_eq!(status(&first).await.expect("status").state, State::On);
    assert_eq!(template_body(&first, "mine"), None);
    assert_eq!(template_body(&second, "mine").as_deref(), Some("second only"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_lost_key_is_replaced_by_a_reset_that_keeps_local_decisions() {
    let service = service().await;
    let (first, second) = pair(&service).await;
    save_template(&second, "kept", "still here");
    sync(&second).await.expect("sent");
    assert_eq!(reset(&first).await.expect("reset").state, State::NotSetUp);
    assert_eq!(sync(&second).await.expect_err("old key").code, KEY_CHANGED);
    assert_eq!(template_body(&second, "kept").as_deref(), Some("still here"));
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
            stored
                .iter()
                .all(|bytes| !bytes.windows(secret.len()).any(|at| at == secret.as_bytes())),
            "the server stored {secret}"
        );
    }
}
