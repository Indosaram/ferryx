// Copyright 2026 Maho Browser. All rights reserved.

//! Delete must move to the account's Trash folder, and only expunge once the
//! message is already there or the user confirmed a permanent delete. With no
//! Trash folder a plain delete is refused with `MAIL_NO_TRASH` (B10).
//! `uid = 0` clears the remote identity so `mutate_location` performs its
//! local step without an IMAP server.
//!
//! The pool is one connection behind a mutex and `mutate_location` takes its
//! own leases, so every test scopes its connection and drops it before the
//! call.

use super::*;

const TRASH_ID: &str = "fold-trash";

fn seed_trash_folder(ctx: &crate::state::AppCtx) {
    ctx.pool
        .get()
        .unwrap()
        .execute(
            "INSERT INTO folders (id, account_id, name, path, folder_type)
             VALUES (?1, 'acc1', 'Trash', '[Gmail]/Trash', 'trash')",
            [TRASH_ID],
        )
        .expect("seed trash folder");
}

fn clear_remote_identity(ctx: &crate::state::AppCtx, email_id: &str) {
    ctx.pool
        .get()
        .unwrap()
        .execute("UPDATE emails SET uid = 0 WHERE id = ?1", [email_id])
        .expect("clear uid");
}

fn folder_of(ctx: &crate::state::AppCtx, email_id: &str) -> Option<String> {
    ctx.pool
        .get()
        .unwrap()
        .query_row(
            "SELECT folder_id FROM emails WHERE id = ?1",
            [email_id],
            |r| r.get(0),
        )
        .optional()
        .expect("folder lookup")
}

fn move_into_trash(ctx: &crate::state::AppCtx, email_id: &str) {
    let conn = ctx.pool.get().unwrap();
    ferryx_mail_core::services::email::move_email(&conn, email_id, TRASH_ID)
        .expect("move into trash");
}

#[test]
fn delete_outside_trash_moves_to_the_trash_folder() {
    let ctx = crate::test_support::ctx(crate::test_support::pool_with_seeded_data());
    seed_trash_folder(&ctx);
    clear_remote_identity(&ctx, "em1");

    mutate_location(&ctx, "em1", Relocation::Delete).expect("delete should succeed");

    assert_eq!(
        folder_of(&ctx, "em1").as_deref(),
        Some(TRASH_ID),
        "Delete from the Inbox must move the message into Trash, not expunge it"
    );
}

#[test]
fn delete_inside_trash_expunges_permanently() {
    let ctx = crate::test_support::ctx(crate::test_support::pool_with_seeded_data());
    seed_trash_folder(&ctx);
    move_into_trash(&ctx, "em1");
    clear_remote_identity(&ctx, "em1");

    mutate_location(&ctx, "em1", Relocation::Delete).expect("delete should succeed");

    assert_eq!(
        folder_of(&ctx, "em1"),
        None,
        "Delete inside Trash must remove the message for good"
    );
}

#[test]
fn delete_without_a_trash_folder_is_refused_with_no_trash_code() {
    let ctx = crate::test_support::ctx(crate::test_support::pool_with_seeded_data());
    clear_remote_identity(&ctx, "em1");

    let error = mutate_location(&ctx, "em1", Relocation::Delete)
        .expect_err("a delete that would be permanent must not run unconfirmed");

    assert!(
        error.to_string().contains(MAIL_NO_TRASH),
        "the refusal must carry the MAIL_NO_TRASH code: {error}"
    );
    assert_eq!(
        folder_of(&ctx, "em1").as_deref(),
        Some("fold1"),
        "a refused delete must leave the message where it was"
    );
    let queued = ferryx_mail_core::services::offline_queue::list_pending_mutations(
        &ctx.pool.get().unwrap(),
        "acc1",
    )
    .unwrap();
    assert!(
        queued.is_empty(),
        "a refused delete must queue no server intent"
    );
}

#[test]
fn delete_without_trash_refuses_with_a_remote_identity_and_queues_nothing() {
    let ctx = crate::test_support::ctx(crate::test_support::pool_with_seeded_data());
    ctx.pool
        .get()
        .unwrap()
        .execute("UPDATE folders SET uid_validity=1234 WHERE id='fold1'", [])
        .unwrap();

    assert!(mutate_location(&ctx, "em1", Relocation::Delete).is_err());
    let queued = ferryx_mail_core::services::offline_queue::list_pending_mutations(
        &ctx.pool.get().unwrap(),
        "acc1",
    )
    .unwrap();
    assert!(
        queued.is_empty(),
        "no UID EXPUNGE intent may exist before confirmation"
    );
}

#[test]
fn confirmed_permanent_delete_removes_the_message_without_trash() {
    let ctx = crate::test_support::ctx(crate::test_support::pool_with_seeded_data());
    clear_remote_identity(&ctx, "em1");

    mutate_location(&ctx, "em1", Relocation::PermanentDelete)
        .expect("permanent delete should succeed");

    assert_eq!(
        folder_of(&ctx, "em1"),
        None,
        "a confirmed permanent delete removes the message"
    );
}

#[test]
fn confirmed_permanent_delete_skips_trash_even_when_one_exists() {
    let ctx = crate::test_support::ctx(crate::test_support::pool_with_seeded_data());
    seed_trash_folder(&ctx);
    clear_remote_identity(&ctx, "em1");

    mutate_location(&ctx, "em1", Relocation::PermanentDelete)
        .expect("permanent delete should succeed");

    assert_eq!(folder_of(&ctx, "em1"), None);
}

#[test]
fn batch_preflight_refuses_before_changing_anything() {
    let ctx = crate::test_support::ctx(crate::test_support::pool_with_seeded_data());
    // The preflight never reaches the server; only one row may hold the local uid 0 per folder.
    clear_remote_identity(&ctx, "em1");

    let error = ensure_trash_for_all(&ctx, &["em1".to_string(), "em2".to_string()])
        .expect_err("no Trash for the account");

    assert!(error.to_string().contains(MAIL_NO_TRASH));
    assert_eq!(folder_of(&ctx, "em1").as_deref(), Some("fold1"));
    assert_eq!(folder_of(&ctx, "em2").as_deref(), Some("fold1"));
}

#[test]
fn explicit_target_ignores_trash_resolution() {
    let ctx = crate::test_support::ctx(crate::test_support::pool_with_seeded_data());
    seed_trash_folder(&ctx);
    clear_remote_identity(&ctx, "em1");

    mutate_location(&ctx, "em1", Relocation::MoveTo("fold2")).expect("move should succeed");

    assert_eq!(
        folder_of(&ctx, "em1").as_deref(),
        Some("fold2"),
        "An explicit target folder must win over Trash resolution"
    );
}

#[test]
fn trash_folder_for_skips_the_message_own_folder() {
    let pool = crate::test_support::pool_with_seeded_data();
    let conn = pool.get().unwrap();
    conn.execute(
        "INSERT INTO folders (id, account_id, name, path, folder_type)
         VALUES (?1, 'acc1', 'Trash', '[Gmail]/Trash', 'trash')",
        [TRASH_ID],
    )
    .unwrap();
    ferryx_mail_core::services::email::move_email(&conn, "em1", TRASH_ID).expect("move into trash");

    let resolved = trash_folder_for(&conn, "em1").expect("trash lookup");

    assert_eq!(
        resolved, None,
        "A message already in Trash must not be re-targeted at Trash"
    );
    assert_eq!(
        delete_target(&conn, "em1").unwrap(),
        DeleteTarget::AlreadyInTrash
    );
}

#[test]
fn trash_folder_for_is_scoped_to_the_message_account() {
    let pool = crate::test_support::pool_with_seeded_data();
    let conn = pool.get().unwrap();
    conn.execute(
        "INSERT INTO folders (id, account_id, name, path, folder_type)
         VALUES ('other-trash', 'acc2', 'Trash', 'Trash', 'trash')",
        [],
    )
    .unwrap();

    let resolved = trash_folder_for(&conn, "em1").expect("trash lookup");

    assert_eq!(
        resolved, None,
        "Another account's Trash must never be used as the target"
    );
    assert_eq!(delete_target(&conn, "em1").unwrap(), DeleteTarget::NoTrash);
}

#[test]
fn placeholder_uid_still_leaves_a_message_id_addressed_delete() {
    let ctx = crate::test_support::ctx(crate::test_support::pool_with_seeded_data());
    seed_trash_folder(&ctx);
    // The move parks the negative placeholder UID on the row, exactly as the
    // real flow does. Credentials are gone so delivery fails before any network
    // activity and the intent stays queued for inspection.
    move_into_trash(&ctx, "em1");
    {
        let conn = ctx.pool.get().unwrap();
        conn.execute("UPDATE accounts SET password=NULL WHERE id='acc1'", [])
            .unwrap();
        conn.execute(
            "UPDATE folders SET uid_validity=1234 WHERE id=?1",
            [TRASH_ID],
        )
        .unwrap();
    }

    mutate_location(&ctx, "em1", Relocation::Delete).expect("delete should succeed");

    assert_eq!(
        folder_of(&ctx, "em1"),
        None,
        "Delete inside Trash must still remove the local row"
    );
    let queued = ferryx_mail_core::services::offline_queue::list_pending_mutations(
        &ctx.pool.get().unwrap(),
        "acc1",
    )
    .unwrap();
    assert_eq!(
        queued.len(),
        1,
        "a placeholder UID must not drop the durable server intent"
    );
    assert_eq!(queued[0].mutation_type, "delete");
    assert_eq!(queued[0].folder_path.as_deref(), Some("[Gmail]/Trash"));
    assert!(
        !queued[0].is_dead_letter(),
        "an unreachable server must not count as a failed attempt"
    );
    assert_eq!(queued[0].attempts(), 0);
    let payload: serde_json::Value =
        serde_json::from_str(queued[0].payload_json.as_deref().unwrap()).unwrap();
    assert_eq!(
        payload.get("message_id").and_then(|value| value.as_str()),
        Some("<msg1@example.com>"),
        "the intent must carry the Message-ID it can be resolved by"
    );
}

#[test]
fn delivery_dead_letters_a_mutation_that_cannot_name_its_message() {
    let ctx = crate::test_support::ctx(crate::test_support::pool_with_seeded_data());
    let queued = {
        let conn = ctx.pool.get().unwrap();
        conn.execute("UPDATE folders SET uid_validity=1234 WHERE id='fold1'", [])
            .unwrap();
        ferryx_mail_core::services::offline_queue::queue_mutation(
            &conn, "acc1", 0, "INBOX", "delete", None,
        )
        .unwrap();
        ferryx_mail_core::services::offline_queue::list_pending_mutations(&conn, "acc1").unwrap()
    };

    let outcome = mail_replay::deliver(&ctx.pool, &ctx.credential_key, &queued[0]).unwrap();

    assert!(
        matches!(outcome, mail_replay::Outcome::Discarded(_)),
        "a mutation with neither a UID nor a Message-ID can never be delivered: {outcome:?}"
    );
    let conn = ctx.pool.get().unwrap();
    let rows =
        ferryx_mail_core::services::offline_queue::list_pending_mutations(&conn, "acc1").unwrap();
    assert_eq!(rows.len(), 1, "a dead letter is kept for inspection");
    assert!(rows[0].is_dead_letter());
    assert!(
        ferryx_mail_core::services::offline_queue::list_deliverable_mail_mutations(&conn, "acc1")
            .unwrap()
            .is_empty(),
        "a dead letter must not block newer intents"
    );
}

#[test]
fn delivery_drops_an_intent_whose_mailbox_epoch_changed() {
    let ctx = crate::test_support::ctx(crate::test_support::pool_with_seeded_data());
    let queued = {
        let conn = ctx.pool.get().unwrap();
        conn.execute("UPDATE folders SET uid_validity=999 WHERE id='fold1'", [])
            .unwrap();
        ferryx_mail_core::services::offline_queue::queue_mutation(
            &conn, "acc1", 1, "INBOX", "star", None,
        )
        .unwrap();
        // Sync then adopted a new epoch: UID 1 now names another message.
        conn.execute("UPDATE folders SET uid_validity=1234 WHERE id='fold1'", [])
            .unwrap();
        ferryx_mail_core::services::offline_queue::list_pending_mutations(&conn, "acc1").unwrap()
    };

    let outcome = mail_replay::deliver(&ctx.pool, &ctx.credential_key, &queued[0]).unwrap();

    assert!(
        matches!(outcome, mail_replay::Outcome::Discarded(_)),
        "{outcome:?}"
    );
    let conn = ctx.pool.get().unwrap();
    assert!(
        ferryx_mail_core::services::offline_queue::list_pending_mutations(&conn, "acc1")
            .unwrap()
            .is_empty(),
        "an intent from an old epoch is dropped, not retried"
    );
    assert!(
        !ferryx_mail_core::services::offline_queue::has_pending_mail_mutation(
            &conn, "acc1", "INBOX", 1
        )
        .unwrap(),
        "the dropped intent must stop hiding the UID from sync"
    );
}

#[test]
fn delivery_to_an_unreachable_server_is_not_counted() {
    let ctx = crate::test_support::ctx(crate::test_support::pool_with_seeded_data());
    let queued = {
        let conn = ctx.pool.get().unwrap();
        conn.execute("UPDATE folders SET uid_validity=1234 WHERE id='fold1'", [])
            .unwrap();
        // Unroutable host on a closed port: connect fails without the server.
        conn.execute(
            "UPDATE accounts SET imap_host='127.0.0.1', imap_port=1 WHERE id='acc1'",
            [],
        )
        .unwrap();
        ferryx_mail_core::services::offline_queue::queue_mutation(
            &conn, "acc1", 1, "INBOX", "star", None,
        )
        .unwrap();
        ferryx_mail_core::services::offline_queue::list_pending_mutations(&conn, "acc1").unwrap()
    };

    let outcome = mail_replay::deliver(&ctx.pool, &ctx.credential_key, &queued[0]).unwrap();

    assert!(
        matches!(outcome, mail_replay::Outcome::Unreachable(_)),
        "{outcome:?}"
    );
    let conn = ctx.pool.get().unwrap();
    let rows =
        ferryx_mail_core::services::offline_queue::list_deliverable_mail_mutations(&conn, "acc1")
            .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(
        rows[0].attempts(),
        0,
        "being offline must not use up delivery attempts"
    );
}
