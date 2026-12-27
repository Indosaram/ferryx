use std::sync::Arc;

use serde_json::json;

use super::*;

/// Clears the process-wide context even when an assertion fails.
struct ClearCtx;

impl Drop for ClearCtx {
    fn drop(&mut self) {
        crate::state::clear_ctx_for_test();
    }
}

fn seeded(protocol: &str) -> crate::state::AppCtx {
    let ctx = crate::test_support::ctx(crate::test_support::pool_with_seeded_data());
    let conn = ctx.pool.get().unwrap();
    conn.execute_batch(
        "UPDATE folders SET uid_validity = 1 WHERE id = 'fold1';
         INSERT INTO folders (id, account_id, name, path, folder_type, uid_validity)
             VALUES ('archive', 'acc1', 'Archive', 'Archive', 'archive', 1);",
    )
    .unwrap();
    conn.execute(
        "UPDATE accounts SET protocol = ?1 WHERE id = 'acc1'",
        [protocol],
    )
    .unwrap();
    crate::credentials::store_encrypted_credential(
        &conn,
        &ctx.credential_key,
        "acc1",
        "password",
        "fixture",
    )
    .unwrap();
    drop(conn);
    ctx
}

/// A message moved locally from INBOX to Archive, whose move is still queued.
fn moved(conn: &rusqlite::Connection, id: &str, uid: i64, extra: serde_json::Value) {
    conn.execute(
        "INSERT INTO remote_uids (folder_id, remote_id, uid) VALUES ('fold1', ?1, ?2)",
        rusqlite::params![id, uid],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO emails (id, account_id, folder_id, uid, message_id, subject, date, remote_id)
         VALUES (?1, 'acc1', 'archive', ?2, '<same@x.test>', 'Copy', '2026-01-01T00:00:00Z', ?1)",
        rusqlite::params![id, -uid],
    )
    .unwrap();
    offline_queue::queue_mutation_with_payload(
        conn,
        "acc1",
        uid,
        "INBOX",
        "move",
        Some("Archive"),
        Some(&extra),
    )
    .unwrap();
}

fn place(conn: &rusqlite::Connection, id: &str) -> (String, i64) {
    conn.query_row(
        "SELECT folder_id, uid FROM emails WHERE id = ?1",
        [id],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )
    .unwrap()
}

#[test]
fn pop3_copies_moved_by_a_rule_are_delivered_and_keep_their_bytes() {
    let _guard = crate::test_support::global_ctx_guard();
    let ctx = Arc::new(seeded("pop3"));
    crate::state::set_ctx(Arc::clone(&ctx)).unwrap();
    let _clear = ClearCtx;
    let queued = {
        let conn = ctx.pool.get().unwrap();
        for (id, uid) in [("one", 11), ("two", 12)] {
            conn.execute(
                "INSERT INTO pop3_messages (account_id, uidl, folder, raw, complete, on_server)
                 VALUES ('acc1', ?1, 'INBOX', x'41', 1, 0)",
                [id],
            )
            .unwrap();
            let rule = json!({
                "message_id": "<same@x.test>",
                "rule_id": "rule",
                "rule_revision": 1,
                "message_key": id,
            });
            moved(&conn, id, uid, rule);
        }
        offline_queue::list_deliverable_mail_mutations(&conn, "acc1").unwrap()
    };

    let outcomes = deliver_batch(&ctx.pool, &ctx.credential_key, &queued).unwrap();

    assert_eq!(outcomes.len(), 2);
    assert!(outcomes
        .iter()
        .all(|outcome| matches!(outcome, Outcome::Delivered)));
    let conn = ctx.pool.get().unwrap();
    let (one, two) = (place(&conn, "one"), place(&conn, "two"));
    assert_eq!((one.0.as_str(), two.0.as_str()), ("archive", "archive"));
    assert!(one.1 > 0 && two.1 > 0 && one.1 != two.1);
    let kept: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM pop3_messages WHERE raw IS NOT NULL",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(kept, 2);
}

#[test]
fn a_refused_change_restores_only_its_own_message_unless_its_place_is_lost() {
    let ctx = seeded("graph");
    let queued = {
        let conn = ctx.pool.get().unwrap();
        conn.execute(
            "INSERT INTO folder_sync_state (folder_id, sync_state) VALUES ('fold1', 'link')",
            [],
        )
        .unwrap();
        for (kind, uid) in [("star", 1), ("delete", 2)] {
            conn.execute(
                "INSERT INTO remote_uids (folder_id, remote_id, uid) VALUES ('fold1', ?1, ?2)",
                rusqlite::params![kind, uid],
            )
            .unwrap();
            offline_queue::queue_mutation(&conn, "acc1", uid, "INBOX", kind, None).unwrap();
        }
        moved(&conn, "one", 7, json!({"message_id": "<same@x.test>"}));
        moved(&conn, "lost", 8, json!({"message_id": "<same@x.test>"}));
        store::remove_messages(&conn, "fold1", &["lost".to_string()]).unwrap();
        offline_queue::list_deliverable_mail_mutations(&conn, "acc1").unwrap()
    };
    let refuse = |uid: i64| {
        let mutation = queued.iter().find(|row| row.email_uid == Some(uid));
        let denied = Failure::Permanent("denied".into());
        settle_failure(&ctx.pool, mutation.unwrap(), denied).unwrap();
        let conn = ctx.pool.get().unwrap();
        let cursor = store::load_cursor(&conn, "fold1").unwrap();
        (cursor.state, cursor.reread)
    };
    let link = Some("link".to_string());

    assert_eq!(refuse(7), (link.clone(), vec![]));
    assert_eq!(
        place(&ctx.pool.get().unwrap(), "one"),
        ("fold1".to_string(), 7)
    );
    assert_eq!(refuse(1), (link.clone(), vec!["star".to_string()]));
    let both = vec!["delete".to_string(), "star".to_string()];
    assert_eq!(refuse(2), (link, both.clone()));
    assert_eq!(refuse(8), (None, both));
}

#[test]
fn a_network_error_without_a_session_is_unreachable() {
    let network = AppError::Network("throttled".into());
    let refused = AppError::Validation("denied".into());
    let failed = AppError::Server("failed (500)".into());
    for (protocol, unreachable) in [("pop3", true), ("imap", false)] {
        let ctx = seeded(protocol);
        let resolved = resolve_account_auth_pooled(&ctx.pool, &ctx.credential_key, "acc1").unwrap();
        let backend =
            crate::account::open_backend(crate::account::mailbox_config(&resolved)).unwrap();
        assert_eq!(is_unreachable(backend.as_ref(), &network), unreachable);
        assert!(!is_unreachable(backend.as_ref(), &refused));
        assert!(!is_unreachable(backend.as_ref(), &failed));
    }
    assert!(matches!(classify(failed), Failure::Counted(_)));
}
