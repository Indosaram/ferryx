use super::*;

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
        },
    );

    assert!(stale.is_err());
    assert_eq!(stored(&conn), [(1, "a".into())]);
}
