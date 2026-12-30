use super::*;

fn fixture() -> (crate::state::AppCtx, FolderSyncTarget) {
    let ctx = crate::test_support::ctx(crate::test_support::pool_with_seeded_data());
    let conn = ctx.pool.get().unwrap();
    conn.execute(
        "UPDATE folders SET uid_validity=1234,last_synced_uid=2 WHERE id='fold1'",
        [],
    )
    .unwrap();
    let folder = super::super::sync_targets(&conn, "acc1")
        .unwrap()
        .into_iter()
        .find(|folder| folder.id == "fold1")
        .unwrap();
    drop(conn);
    (ctx, folder)
}

fn uids(selection: &Selection) -> Vec<u32> {
    selection
        .messages
        .iter()
        .map(|message| message.uid)
        .collect()
}

#[test]
fn review_stale_flags_cannot_undo_committed_user_action() {
    let (ctx, folder) = fixture();
    let mut conn = ctx.pool.get().unwrap();
    let snapshot = Snapshot {
        selection: select(&conn, &folder).unwrap(),
        flags: vec![(1, false, false), (2, true, true)],
    };
    ferryx_mail_core::services::email::mark_read(&conn, "em1").unwrap();
    apply(&conn, &folder, &snapshot).unwrap();
    let env = ImapEnvelope {
        internal_date: None,
        uid: 1,
        remote_id: None,
        message_id: "same".into(),
        in_reply_to: None,
        subject: "same".into(),
        from_address: "sender@test".into(),
        from_name: None,
        to_addresses: vec![],
        cc_addresses: vec![],
        date: "2026-09-14T00:00:00Z".into(),
        flags: vec![],
        size: 1,
        has_attachments: false,
        attachments: vec![],
    };
    let envs = [env];
    super::super::sync_envelopes_with_snapshots(
        &mut conn,
        "acc1",
        &folder,
        &envs,
        1234,
        Some(&envs),
        Some(&snapshot),
        Some(1),
    )
    .unwrap();
    let read: bool = conn
        .query_row("SELECT is_read FROM emails WHERE id='em1'", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert!(
        read,
        "pre-action snapshot reverted successfully committed mark-read"
    );
}

#[test]
fn review_pending_flags_survive_both_reconciliation_paths() {
    for envelope_page in [false, true] {
        let (ctx, folder) = fixture();
        let mut conn = ctx.pool.get().unwrap();
        ferryx_mail_core::services::email::mark_read(&conn, "em1").unwrap();
        ferryx_mail_core::services::offline_queue::queue_mutation(
            &conn,
            "acc1",
            1,
            "INBOX",
            "mark_read",
            None,
        )
        .unwrap();
        let snapshot = Snapshot {
            selection: select(&conn, &folder).unwrap(),
            flags: vec![(1, false, false), (2, true, true)],
        };
        if envelope_page {
            let env = ImapEnvelope {
                internal_date: None,
                uid: 1,
                remote_id: None,
                message_id: "same".into(),
                in_reply_to: None,
                subject: "same".into(),
                from_address: "sender@test".into(),
                from_name: None,
                to_addresses: vec![],
                cc_addresses: vec![],
                date: "2026-09-14T00:00:00Z".into(),
                flags: vec![],
                size: 1,
                has_attachments: false,
                attachments: vec![],
            };
            super::super::sync_envelopes_with_snapshots(
                &mut conn,
                "acc1",
                &folder,
                &[],
                1234,
                Some(&[env]),
                Some(&snapshot),
                Some(1),
            )
            .unwrap();
        } else {
            apply(&conn, &folder, &snapshot).unwrap();
        }
        let read: bool = conn
            .query_row("SELECT is_read FROM emails WHERE id='em1'", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert!(
            read,
            "provider flags overwrote pending offline intent (envelopes={envelope_page})"
        );
    }
}

#[test]
fn committed_cursor_is_visible_to_a_later_read_and_wraps() {
    let (ctx, folder) = fixture();
    {
        let mut first = ctx.pool.get().unwrap();
        let selection = select(&first, &folder).unwrap();
        assert_eq!(uids(&selection), [1, 2]);
        let tx = first.transaction().unwrap();
        apply(
            &tx,
            &folder,
            &Snapshot {
                selection,
                flags: vec![(1, true, false), (2, true, true)],
            },
        )
        .unwrap();
        tx.commit().unwrap();
    }
    let second = ctx.pool.get().unwrap();
    let wrapped = select(&second, &folder).unwrap();
    assert_eq!(wrapped.cursor, 2);
    assert_eq!(uids(&wrapped), [1, 2]);
}

#[test]
fn failed_checkpoint_rolls_back_remote_flag_and_delete_changes() {
    let (ctx, folder) = fixture();
    let mut conn = ctx.pool.get().unwrap();
    conn.execute_batch(
        "CREATE TRIGGER reject_reconciliation BEFORE UPDATE OF reconciliation_uid ON folders
        BEGIN SELECT RAISE(FAIL,'fixture checkpoint failure'); END;",
    )
    .unwrap();
    let snapshot = Snapshot {
        selection: select(&conn, &folder).unwrap(),
        flags: vec![(1, true, true)],
    };

    let result = super::super::sync_envelopes_with_snapshots(
        &mut conn,
        "acc1",
        &folder,
        &[],
        1234,
        None,
        Some(&snapshot),
        None,
    );

    assert!(result.is_err());
    let state: (i64, bool, bool, u32) = conn
        .query_row(
            "SELECT (SELECT count(*) FROM emails), is_read, is_starred,
         (SELECT reconciliation_uid FROM folders WHERE id='fold1') FROM emails WHERE id='em1'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .unwrap();
    assert_eq!(state, (2, false, false, 0));
}

#[test]
fn stale_page_cannot_delete_after_another_checkpoint_advances() {
    let (ctx, folder) = fixture();
    let conn = ctx.pool.get().unwrap();
    let snapshot = Snapshot {
        selection: select(&conn, &folder).unwrap(),
        flags: Vec::new(),
    };
    conn.execute(
        "UPDATE folders SET reconciliation_uid=2 WHERE id='fold1'",
        [],
    )
    .unwrap();

    apply(&conn, &folder, &snapshot).unwrap();

    let count: i64 = conn
        .query_row("SELECT count(*) FROM emails", [], |row| row.get(0))
        .unwrap();
    assert_eq!(count, 2);
}

#[test]
fn stale_page_cannot_apply_after_cursor_wrap() {
    let (ctx, folder) = fixture();
    let conn = ctx.pool.get().unwrap();
    conn.execute(
        "UPDATE folders SET reconciliation_uid=2 WHERE id='fold1'",
        [],
    )
    .unwrap();
    let stale = Snapshot {
        selection: select(&conn, &folder).unwrap(),
        flags: Vec::new(),
    };
    let fresh = Snapshot {
        selection: select(&conn, &folder).unwrap(),
        flags: vec![(1, true, true), (2, true, true)],
    };
    apply(&conn, &folder, &fresh).unwrap();
    apply(&conn, &folder, &stale).unwrap();
    let count: i64 = conn
        .query_row("SELECT count(*) FROM emails", [], |row| row.get(0))
        .unwrap();
    assert_eq!(count, 2);
}

fn envelope(uid: u32) -> ImapEnvelope {
    ImapEnvelope {
        internal_date: None,
        uid,
        remote_id: None,
        message_id: format!("<{uid}@test>"),
        in_reply_to: None,
        subject: "s".into(),
        from_address: "sender@test".into(),
        from_name: None,
        to_addresses: vec![],
        cc_addresses: vec![],
        date: "2026-09-14T00:00:00Z".into(),
        flags: vec![],
        size: 1,
        has_attachments: false,
        attachments: vec![],
    }
}

fn cached_uids(conn: &rusqlite::Connection, folder_id: &str) -> Vec<u32> {
    let mut statement = conn
        .prepare("SELECT uid FROM emails WHERE folder_id=?1 ORDER BY uid")
        .unwrap();
    let rows = statement.query_map([folder_id], |row| row.get(0)).unwrap();
    rows.map(|row| row.unwrap()).collect()
}

#[test]
fn short_page_of_a_large_mailbox_never_deletes_older_rows() {
    let (ctx, folder) = fixture();
    let mut conn = ctx.pool.get().unwrap();
    // The newest page came back with one message, but the mailbox holds 1200:
    // the page proves nothing below its own minimum UID (B7).
    super::super::sync_envelopes_with_snapshots(
        &mut conn,
        "acc1",
        &folder,
        &[],
        1234,
        Some(&[envelope(2)]),
        None,
        Some(1200),
    )
    .unwrap();
    assert_eq!(
        cached_uids(&conn, "fold1"),
        [1, 2],
        "older cached mail was deleted on a short page"
    );

    // Once EXISTS says the page is the whole mailbox, absence means deletion.
    super::super::sync_envelopes_with_snapshots(
        &mut conn,
        "acc1",
        &folder,
        &[],
        1234,
        Some(&[envelope(2)]),
        None,
        Some(1),
    )
    .unwrap();
    assert_eq!(cached_uids(&conn, "fold1"), [2]);
}

#[test]
fn page_shorter_than_exists_within_one_page_does_not_claim_full_coverage() {
    let (ctx, folder) = fixture();
    let mut conn = ctx.pool.get().unwrap();
    super::super::sync_envelopes_with_snapshots(
        &mut conn,
        "acc1",
        &folder,
        &[],
        1234,
        Some(&[envelope(2)]),
        None,
        Some(2),
    )
    .unwrap();
    assert_eq!(cached_uids(&conn, "fold1"), [1, 2]);
    assert!(
        !super::super::covers_whole_mailbox(1, None),
        "unknown EXISTS never proves coverage"
    );
    assert!(!super::super::covers_whole_mailbox(500, Some(501)));
    assert!(super::super::covers_whole_mailbox(500, Some(500)));
}

fn listed(paths: &[&str]) -> Vec<ferryx_mail_core::folder_normalize::FolderMetadata> {
    paths
        .iter()
        .map(|path| ferryx_mail_core::folder_normalize::FolderMetadata {
            raw_path: path.to_string(),
            display_name: path.to_string(),
            attributes: vec![],
            is_selectable: true,
            is_canonical: true,
            delimiter: Some("/".into()),
        })
        .collect()
}

fn seed_projects_folder(conn: &rusqlite::Connection) {
    conn.execute("INSERT INTO folders (id, account_id, name, path, folder_type) VALUES ('fold-projects','acc1','Projects','Projects','custom')", []).unwrap();
    conn.execute("INSERT INTO emails (id, account_id, folder_id, uid, message_id, subject, date) VALUES ('proj1','acc1','fold-projects',5,'<p@test>','p','2026-09-14T00:00:00Z')", []).unwrap();
}

fn projects_exists(conn: &rusqlite::Connection) -> bool {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM folders WHERE id='fold-projects')",
        [],
        |row| row.get(0),
    )
    .unwrap()
}

#[test]
fn a_folder_is_deleted_only_after_consecutive_list_misses() {
    let (ctx, _) = fixture();
    let mut conn = ctx.pool.get().unwrap();
    seed_projects_folder(&conn);
    let without = listed(&["INBOX", "Sent"]);
    for _ in 1..super::super::FOLDER_MISSING_LISTS_BEFORE_DELETE {
        let missing = super::super::sync_folders(&mut conn, "acc1", &without).unwrap();
        assert!(missing.contains("Projects"));
        assert!(
            projects_exists(&conn),
            "one LIST miss deleted a folder and its mail"
        );
    }
    // Listed again: the count starts over.
    super::super::sync_folders(&mut conn, "acc1", &listed(&["INBOX", "Sent", "Projects"])).unwrap();
    for _ in 1..super::super::FOLDER_MISSING_LISTS_BEFORE_DELETE {
        super::super::sync_folders(&mut conn, "acc1", &without).unwrap();
    }
    assert!(
        projects_exists(&conn),
        "misses before a successful LIST were still counted"
    );
    super::super::sync_folders(&mut conn, "acc1", &without).unwrap();
    assert!(
        !projects_exists(&conn),
        "a folder gone from consecutive LISTs must be removed"
    );
}

#[test]
fn a_truncated_list_never_deletes_folders() {
    let (ctx, _) = fixture();
    let mut conn = ctx.pool.get().unwrap();
    seed_projects_folder(&conn);
    for _ in 0..(super::super::FOLDER_MISSING_LISTS_BEFORE_DELETE * 2) {
        super::super::sync_folders(&mut conn, "acc1", &listed(&[])).unwrap();
        super::super::sync_folders(&mut conn, "acc1", &listed(&["Sent"])).unwrap();
    }
    assert!(
        projects_exists(&conn),
        "an empty or INBOX-less LIST removed a folder"
    );
    let inbox: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM folders WHERE id='fold1')",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(inbox);
}

#[test]
fn a_missing_folder_with_pending_intent_or_local_rows_is_kept() {
    for local_state in ["pending", "placeholder"] {
        let (ctx, _) = fixture();
        let mut conn = ctx.pool.get().unwrap();
        seed_projects_folder(&conn);
        match local_state {
            "pending" => {
                ferryx_mail_core::services::offline_queue::queue_mutation(
                    &conn, "acc1", 5, "Projects", "star", None,
                )
                .unwrap();
            }
            _ => {
                conn.execute("UPDATE emails SET uid=-7 WHERE id='proj1'", [])
                    .unwrap();
            }
        }
        for _ in 0..(super::super::FOLDER_MISSING_LISTS_BEFORE_DELETE + 1) {
            super::super::sync_folders(&mut conn, "acc1", &listed(&["INBOX", "Sent"])).unwrap();
        }
        assert!(
            projects_exists(&conn),
            "{local_state}: a folder holding local-only state was deleted"
        );
    }
}

#[test]
fn unchanged_flag_reconciliation_skips_noop_writes_and_keeps_counts_exact() {
    let (ctx, folder) = fixture();
    let conn = ctx.pool.get().unwrap();
    // em1: is_read=false, is_starred=false; em2: is_read=true, is_starred=true.
    let snapshot = Snapshot {
        selection: select(&conn, &folder).unwrap(),
        flags: vec![(1, false, false), (2, true, true)],
    };
    let before: i64 = conn
        .query_row("SELECT total_changes()", [], |r| r.get(0))
        .unwrap();
    apply(&conn, &folder, &snapshot).unwrap();
    let after: i64 = conn
        .query_row("SELECT total_changes()", [], |r| r.get(0))
        .unwrap();
    // Only the single `UPDATE folders` row should be written (0 writes to `emails`).
    assert_eq!(
        after - before,
        1,
        "unchanged flags must not write rows in emails"
    );
    let counts: (i64, i64) = conn
        .query_row(
            "SELECT total_count, unread_count FROM folders WHERE id = 'fold1'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(counts, (2, 1));
}

#[test]
#[ignore = "10WH benchmark"]
fn bench_10wh_sync_commit_50k_emails_500_pending_mutations() {
    let (ctx, mut folder) = fixture();
    let mut conn = ctx.pool.get().unwrap();
    let tx = conn.unchecked_transaction().unwrap();
    {
        let mut ins_email = tx
            .prepare(
                "INSERT INTO emails (id, account_id, folder_id, uid, message_id, subject, from_address, date, is_read, is_starred, body_text)
                 VALUES (?1, 'acc1', 'fold1', ?2, ?3, 'Subject', 'a@example.com', '2025-05-01T12:00:00Z', ?4, 0, 'hello body text invoice')",
            )
            .unwrap();
        for i in 10..=50_009_i64 {
            ins_email
                .execute(params![
                    format!("sc-{i}"),
                    i,
                    format!("<sc-{i}@example.com>"),
                    if i % 5 == 0 { 0 } else { 1 },
                ])
                .unwrap();
        }
        let mut ins_mut = tx
            .prepare(
                "INSERT INTO pending_mutations (id, account_id, email_uid, folder_path, mutation_type, payload_json)
                 VALUES (?1, 'acc1', ?2, 'INBOX', 'mark_read', '{\"uid_validity\":1234}')",
            )
            .unwrap();
        for m in 10..510_i64 {
            ins_mut.execute(params![format!("pm-{m}"), m]).unwrap();
        }
        tx.execute(
            "UPDATE folders SET last_synced_uid = 50009 WHERE id = 'fold1'",
            [],
        )
        .unwrap();
    }
    tx.commit().unwrap();
    folder.last_synced_uid = 50_009;

    let recent_500: Vec<ImapEnvelope> = (49_510..=50_009_u32)
        .map(|uid| {
            let mut env = envelope(uid);
            if uid % 5 != 0 {
                env.flags = vec!["\\Seen".to_string()];
            }
            env
        })
        .collect();
    let selection = select(&conn, &folder).unwrap();
    let flags: Vec<(u32, bool, bool)> = selection
        .messages
        .iter()
        .map(|m| (m.uid, m.uid % 5 != 0, false))
        .collect();
    let snapshot = Snapshot { selection, flags };

    let t0 = std::time::Instant::now();
    super::super::sync_envelopes_with_snapshots(
        &mut conn,
        "acc1",
        &folder,
        &recent_500,
        1234,
        Some(&recent_500),
        Some(&snapshot),
        Some(50_002),
    )
    .unwrap();
    let commit_ms = t0.elapsed().as_secs_f64() * 1000.0;
    eprintln!("10WH_BENCH sync_commit_50k_500pending: folder_commit={commit_ms:.2}ms");
}
