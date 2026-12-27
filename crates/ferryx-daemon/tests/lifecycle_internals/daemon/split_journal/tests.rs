use super::*;
use tempfile::tempdir;

fn entry(id: &str, expiry: u64, session_id: Option<&str>) -> SplitJournalEntry {
    SplitJournalEntry {
        request_id: id.to_owned(),
        fingerprint: format!("fingerprint-{id}"),
        expires_at_unix_ms: expiry,
        session_id: session_id.map(str::to_owned),
        cancel_requested: false,
        tombstone: false,
        outcome: None,
    }
}

#[test]
fn local_split_reliability_round_trips_entries_after_reopen() {
    let dir = tempdir().expect("temporary journal directory");
    let expected = entry("request-1", 500, Some("session-1"));
    SplitJournal::open(dir.path())
        .expect("open")
        .upsert(&expected)
        .expect("persist entry");
    let reopened = SplitJournal::open(dir.path()).expect("reopen");
    assert_eq!(reopened.load("request-1").expect("load"), Some(expected));
}

#[test]
fn local_split_reliability_tombstone_is_idempotent_and_blocks_creation() {
    let dir = tempdir().expect("temporary journal directory");
    let journal = SplitJournal::open(dir.path()).expect("open");
    journal
        .tombstone("request-2", "fingerprint-request-2")
        .expect("tombstone");
    journal
        .tombstone("request-2", "fingerprint-request-2")
        .expect("repeat tombstone");
    let cancelled = journal.load("request-2").expect("load").expect("record");
    assert!(cancelled.cancel_requested && cancelled.tombstone);
    journal
        .upsert(&entry("request-2", 900, None))
        .expect("retry cannot overwrite tombstone");
    let still_cancelled = journal.load("request-2").expect("load").expect("record");
    assert!(still_cancelled.tombstone && still_cancelled.cancel_requested);
}

#[test]
fn local_split_reliability_expired_records_keep_creation_fences() {
    let dir = tempdir().expect("temporary journal directory");
    let journal = SplitJournal::open(dir.path()).expect("open");
    journal
        .upsert(&entry("pending", 10, None))
        .expect("pending");
    journal
        .upsert(&entry("created", 10, Some("s1")))
        .expect("created");
    journal
        .upsert(&entry("future", 100, Some("s2")))
        .expect("future");
    journal.tombstone("cancelled", "fp").expect("cancelled");
    assert_eq!(journal.purge_expired(10).expect("purge"), 1);
    let remaining = journal.list().expect("list");
    assert!(remaining.iter().any(|item| item.request_id == "pending"));
    assert!(remaining.iter().any(|item| item.request_id == "future"));
    assert!(remaining
        .iter()
        .any(|item| item.request_id == "created" && item.tombstone));
    assert!(remaining
        .iter()
        .any(|item| item.request_id == "cancelled" && item.tombstone));
}

#[test]
fn local_split_reliability_reservation_survives_reopen_without_second_creation() {
    let dir = tempdir().unwrap();
    let journal = SplitJournal::open(dir.path()).unwrap();
    let pending = entry("reserved", 900, None);
    assert!(journal.begin(&pending).unwrap());
    drop(journal);
    let journal = SplitJournal::open(dir.path()).unwrap();
    assert!(!journal.begin(&pending).unwrap());
    let mut conflicting = pending;
    conflicting.fingerprint = "different".into();
    assert!(matches!(
        journal.begin(&conflicting),
        Err(SplitJournalError::Conflict)
    ));
}

#[test]
fn local_split_reliability_late_publication_retains_cancelled_child_for_cleanup() {
    let dir = tempdir().expect("temporary journal directory");
    let journal = SplitJournal::open(dir.path()).expect("open");
    let pending = entry("late-child", 900, None);
    assert!(journal.begin(&pending).expect("reserve"));
    journal
        .tombstone("late-child", &pending.fingerprint)
        .expect("cancel");

    journal
        .upsert(&entry("late-child", 900, Some("owned-child")))
        .expect("publish after cancellation");

    let record = SplitJournal::open(dir.path())
        .expect("reopen")
        .load("late-child")
        .expect("load")
        .expect("record");
    assert_eq!(record.session_id.as_deref(), Some("owned-child"));
    assert!(record.cancel_requested && record.tombstone);
    assert_eq!(
        record.outcome,
        Some(crate::daemon::protocol::SplitOperationResult::Cancelled)
    );
    assert!(!journal.begin(&pending).expect("cancelled reservation"));
}

#[test]
fn corrupt_journal_surfaces_typed_error() {
    let dir = tempdir().expect("temporary journal directory");
    fs::write(dir.path().join(JOURNAL_FILE), b"{not-json").expect("write corruption");
    assert!(matches!(
        SplitJournal::open(dir.path()),
        Err(SplitJournalError::CorruptEntry(_))
    ));
}

#[test]
fn local_split_temp_names_are_portable_bounded_and_unique() {
    // The name `cargo test` gives a test thread: `:` is illegal on Windows.
    let test_thread_name =
        "daemon::split_journal::tests::local_split_reliability_round_trips_entries_after_reopen";
    let forbidden = [':', '/', '\\', '*', '?', '"', '<', '>', '|'];

    let first = temp_journal_file_name(Some(test_thread_name));
    let second = temp_journal_file_name(Some(test_thread_name));

    for name in [&first, &second] {
        assert!(
            !name.chars().any(|character| forbidden.contains(&character)),
            "temp name is not portable: {name}"
        );
        assert!(name.len() <= 128, "temp name is not length-bounded: {name}");
        assert!(name.starts_with(&format!(".{JOURNAL_FILE}.tmp-")));
    }
    assert_ne!(first, second, "successive temp names must be unique");

    assert_eq!(
        sanitize_temp_name_tag(test_thread_name).len(),
        TEMP_NAME_TAG_MAX_CHARS
    );
    assert_eq!(sanitize_temp_name_tag(""), "writer");
}
