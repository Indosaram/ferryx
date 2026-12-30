use std::collections::VecDeque;
use std::sync::Mutex;

use ferryx_mail_core::error::AppError;
use ferryx_mail_core::folder_normalize::FolderMetadata;
use ferryx_mail_core::imap_client::BodyFetchWithMdn;
use ferryx_mail_core::mailbox::{Capabilities, MailProtocol};

use super::*;

type Listings = Arc<Mutex<VecDeque<std::result::Result<MessageList, AppError>>>>;

/// Answers each listing with the next of `listings` and reads the messages in `held`.
struct FakeServer {
    listings: Listings,
    held: Vec<ImapEnvelope>,
}

impl MailboxBackend for FakeServer {
    fn capabilities(&self) -> Capabilities {
        MailProtocol::Graph.capabilities()
    }
    fn connect(&mut self) -> std::result::Result<(), AppError> {
        Ok(())
    }
    fn disconnect(&mut self) -> std::result::Result<(), AppError> {
        Ok(())
    }
    fn is_connection_broken(&self) -> bool {
        false
    }
    fn list_folders(&mut self) -> std::result::Result<Vec<FolderMetadata>, AppError> {
        Ok(Vec::new())
    }
    fn folder_epoch(&mut self, _folder: &str) -> std::result::Result<u32, AppError> {
        Ok(1)
    }
    fn list_messages(
        &mut self,
        _folder: &str,
        _request: ListRequest<'_>,
    ) -> std::result::Result<MessageList, AppError> {
        self.listings
            .lock()
            .unwrap()
            .pop_front()
            .expect("an unexpected listing")
    }
    fn fetch_body(
        &mut self,
        _folder: &str,
        _message: &MessageRef,
    ) -> std::result::Result<Option<BodyFetchWithMdn>, AppError> {
        Ok(None)
    }
    fn fetch_attachment(
        &mut self,
        _folder: &str,
        _message: &MessageRef,
        _part_id: &str,
    ) -> std::result::Result<Vec<u8>, AppError> {
        Ok(Vec::new())
    }
    fn fetch_envelopes(
        &mut self,
        _folder: &str,
        messages: &[MessageRef],
    ) -> std::result::Result<Vec<ImapEnvelope>, AppError> {
        Ok(self
            .held
            .iter()
            .filter(|envelope| {
                messages
                    .iter()
                    .any(|message| message.remote_id == envelope.remote_id)
            })
            .cloned()
            .collect())
    }
}

fn listing(messages: Vec<ImapEnvelope>, state: &str) -> MessageList {
    MessageList {
        exists: u32::try_from(messages.len()).unwrap(),
        messages,
        epoch: 1,
        sync_state: Some(state.to_string()),
        removed: Vec::new(),
    }
}

fn database() -> rusqlite::Connection {
    let conn = rusqlite::Connection::open_in_memory().unwrap();
    ferryx_mail_core::db::migrations::run_migrations(&conn).unwrap();
    conn.execute_batch(
        "INSERT INTO accounts (id,email,display_name,auth_type,imap_host,smtp_host,username,protocol)
         VALUES ('acc1','acc1@example.invalid','Account 1','password','localhost','localhost','acc1','graph');
         INSERT INTO folders (id,account_id,name,path,folder_type,last_synced_uid,uid_validity)
         VALUES ('inbox-1','acc1','Inbox','INBOX','inbox',0,1);",
    )
    .unwrap();
    conn
}

fn remote_envelope(remote_id: &str) -> ImapEnvelope {
    ImapEnvelope {
        internal_date: None,
        uid: 0,
        remote_id: Some(remote_id.to_string()),
        message_id: format!("<{remote_id}@example.invalid>"),
        in_reply_to: None,
        subject: remote_id.to_string(),
        from_address: "sender@example.invalid".into(),
        from_name: None,
        to_addresses: vec![],
        cc_addresses: vec![],
        date: "2026-09-05T00:00:00Z".into(),
        flags: vec![],
        size: 100,
        has_attachments: false,
        attachments: vec![],
    }
}

fn store_page(
    conn: &mut rusqlite::Connection,
    envelopes: &[ImapEnvelope],
    cursor: CursorUpdate,
) -> Result<usize> {
    let target = sync_targets(conn, "acc1").unwrap().remove(0);
    sync_envelopes_with_cursor(
        conn,
        "acc1",
        &target,
        envelopes,
        1,
        None,
        None,
        None,
        Some(&cursor),
    )
    .map(|(inserted, _)| inserted)
}

fn stored(conn: &rusqlite::Connection) -> Vec<(u32, String)> {
    conn.prepare("SELECT uid, remote_id FROM emails ORDER BY uid")
        .unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
}

#[test]
fn a_cursor_listing_numbers_ids_persists_the_cursor_and_applies_removals() {
    let mut conn = database();
    let first = [remote_envelope("a"), remote_envelope("b")];
    let inserted = store_page(
        &mut conn,
        &first,
        CursorUpdate {
            from: None,
            to: Some("delta-1".into()),
            removed: vec![],
            started_ms: i64::MAX,
        },
    )
    .unwrap();
    assert_eq!(inserted, 2);
    assert_eq!(stored(&conn), [(1, "a".into()), (2, "b".into())]);

    store_page(
        &mut conn,
        &[remote_envelope("b"), remote_envelope("c")],
        CursorUpdate {
            from: Some("delta-1".into()),
            to: Some("delta-2".into()),
            removed: vec!["a".into()],
            started_ms: i64::MAX,
        },
    )
    .unwrap();

    assert_eq!(stored(&conn), [(2, "b".into()), (3, "c".into())]);
    let cursor = store::load_cursor(&conn, "inbox-1").unwrap();
    assert_eq!(cursor.state.as_deref(), Some("delta-2"));
    assert_eq!(cursor.known_remote_ids, ["b", "c"]);
}

#[test]
fn a_listing_from_an_older_cursor_writes_nothing() {
    let mut conn = database();
    store_page(
        &mut conn,
        &[remote_envelope("a")],
        CursorUpdate {
            from: None,
            to: Some("delta-1".into()),
            removed: vec![],
            started_ms: i64::MAX,
        },
    )
    .unwrap();

    let stale = store_page(
        &mut conn,
        &[remote_envelope("late")],
        CursorUpdate {
            from: None,
            to: Some("late".into()),
            removed: vec!["a".into()],
            started_ms: i64::MAX,
        },
    );

    assert!(stale.is_err());
    assert_eq!(stored(&conn), [(1, "a".into())]);
}

#[test]
fn a_message_marked_for_reading_again_shows_what_the_server_holds() {
    let mut conn = database();
    let page = ["flagged", "deleted", "gone"].map(remote_envelope);
    let first = CursorUpdate {
        from: None,
        to: Some("delta-1".into()),
        removed: vec![],
        started_ms: i64::MAX,
    };
    store_page(&mut conn, &page, first).unwrap();
    // The server refused the star and the delete; the last message has left the server.
    conn.execute_batch(
        "UPDATE emails SET is_starred = 1 WHERE remote_id = 'flagged';
         DELETE FROM emails WHERE remote_id = 'deleted';",
    )
    .unwrap();
    for uid in 1..=3 {
        store::request_reread(&conn, "acc1", "INBOX", uid, None).unwrap();
    }

    let mut server = FakeServer {
        listings: Arc::new(Mutex::new([Ok(listing(vec![], "delta-2"))].into())),
        held: page[..2].to_vec(),
    };
    let target = sync_targets(&conn, "acc1").unwrap().remove(0);
    let cursor = store::load_cursor(&conn, "inbox-1").unwrap();
    let fetched = fetch_by_cursor(&mut server, target, cursor).unwrap();
    let update = fetched.cursor.unwrap();
    assert_eq!(update.from.as_deref(), Some("delta-1"));
    store_page(&mut conn, &fetched.envelopes, update).unwrap();

    assert_eq!(
        stored(&conn),
        [(1, "flagged".into()), (2, "deleted".into())]
    );
    let starred: i64 = conn
        .query_row("SELECT SUM(is_starred) FROM emails", [], |row| row.get(0))
        .unwrap();
    assert_eq!(starred, 0);
    let cursor = store::load_cursor(&conn, "inbox-1").unwrap();
    assert!(cursor.reread.is_empty());
    assert_eq!(cursor.known_remote_ids, ["flagged", "deleted"]);
}

// The std guard serializes the process-global event sink with synchronous tests on other
// threads; each #[tokio::test] owns its runtime, so holding it across awaits cannot deadlock.
#[allow(clippy::await_holding_lock)]
#[tokio::test]
async fn a_bounded_pass_finishes_a_first_listing_and_announces_mail_received_meanwhile() {
    let _guard = crate::test_support::global_ctx_guard();
    let ctx = crate::test_support::ctx_arc(crate::test_support::pool_with_seeded_data());
    let (resolved, inbox) = {
        let conn = ctx.pool.get().unwrap();
        conn.execute_batch(
            r#"DELETE FROM emails;
               INSERT INTO mail_rules (id, account_id, name, priority, is_enabled, conditions_json, actions_json, stop_processing)
               VALUES ('rule', 'acc1', 'Star', 0, 1,
                       '[{"field":"from","operator":"equals","value":"sender@example.invalid"}]',
                       '[{"type":"add_star"}]', 0);"#,
        )
        .unwrap();
        let resolved =
            crate::account::resolve_account_auth(&conn, &ctx.credential_key, "acc1").unwrap();
        (resolved, inbox_target(&conn))
    };
    let received = |id: &str, date: &str| ImapEnvelope {
        date: date.to_string(),
        ..remote_envelope(id)
    };
    // The listing began at 2026-01-01T00:00:00.500Z.
    let partial = store::partial_state(1_767_225_600_500, "next");
    let fresh = received("fresh", "2026-01-01T00:00:00Z");
    let first_part = vec![received("old-1", "2025-12-01T00:00:00Z")];
    let last_part = vec![received("old-2", "2025-12-31T23:59:59Z"), fresh.clone()];
    let listings: Listings = Arc::new(Mutex::new(
        [
            Ok(listing(first_part, &partial)),
            Err(AppError::Network("offline".into())),
            Ok(listing(last_part, "delta-1")),
            // Names the new message once more.
            Ok(listing(vec![fresh], "delta-2")),
        ]
        .into(),
    ));
    let connect = move |_: &AccountAuth| {
        let client: Box<dyn MailboxBackend> = Box::new(FakeServer {
            listings: Arc::clone(&listings),
            held: Vec::new(),
        });
        Ok(client)
    };
    let mut outcome = AccountRunOutcome {
        account_id: "acc1".into(),
        status: AccountRunStatus::Partial,
        inserted: 0,
        folders_synced: 0,
        folders_remaining: 3,
        error: None,
        arrivals: Vec::new(),
    };
    let deadline = std::time::Instant::now() + Duration::from_secs(60);

    let stopped = sync_folder_until(
        &ctx,
        deadline,
        &resolved,
        inbox,
        None,
        connect.clone(),
        &mut outcome,
    )
    .await;
    assert!(stopped.is_err());
    assert_eq!((outcome.inserted, outcome.folders_synced), (1, 0));
    assert_eq!(outcome.folders_remaining, 3);
    assert!(outcome.arrivals.is_empty());

    for (synced, starts_at) in [(1, "partial:"), (2, "delta-1")] {
        let inbox = {
            let conn = ctx.pool.get().unwrap();
            let state = store::sync_state(&conn, "fold1").unwrap().unwrap();
            assert!(state.starts_with(starts_at));
            inbox_target(&conn)
        };
        sync_folder_until(
            &ctx,
            deadline,
            &resolved,
            inbox,
            None,
            connect.clone(),
            &mut outcome,
        )
        .await
        .unwrap();
        assert_eq!((outcome.inserted, outcome.folders_synced), (3, synced));
        let subjects: Vec<_> = outcome.arrivals.iter().map(|mail| &mail.subject).collect();
        assert_eq!(subjects, ["fresh"]);
        let conn = ctx.pool.get().unwrap();
        let starred: String = conn
            .query_row(
                "SELECT GROUP_CONCAT(subject) FROM emails WHERE is_starred = 1",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(starred, "fresh");
    }
}

fn inbox_target(conn: &rusqlite::Connection) -> FolderSyncTarget {
    sync_targets(conn, "acc1")
        .unwrap()
        .into_iter()
        .find(|folder| folder.id == "fold1")
        .unwrap()
}
