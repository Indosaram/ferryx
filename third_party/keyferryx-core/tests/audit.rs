use std::{fs, num::NonZeroU64, path::Path, process::Command};

use keyferryx_core::{
    audit::{Audit, AuditError, Event, Record, VerifyReason, WriterLock},
    identity::{load_for_broker, DeviceId, Identity, MemoryStore},
};

fn identity() -> Identity {
    load_for_broker(&MemoryStore::default(), DeviceId::new()).unwrap()
}

fn record() -> Record {
    Record {
        event: Event::LeaseIssued,
        principal: "session-1".into(),
        item_id: Some("item-1".into()),
        lease_id: Some("lease-1".into()),
        purpose_kind: None,
        approver: None,
    }
}

fn populated(home: &Path, identity: &Identity, count: u64) {
    let guard = WriterLock::acquire(home).unwrap();
    let audit = Audit::open(home, identity, NonZeroU64::new(u64::MAX).unwrap()).unwrap();
    for _ in 0..count {
        audit.append(&guard, &record()).unwrap();
    }
}

#[test]
fn audit_verifies_when_one_hundred_records_are_appended() {
    // Given
    let home = tempfile::tempdir().unwrap();
    let identity = identity();
    populated(home.path(), &identity, 100);
    let audit = Audit::open(home.path(), &identity, NonZeroU64::MIN).unwrap();
    // When
    let summary = audit.verify().unwrap();
    // Then
    assert_eq!(summary.entries, 100);
}

#[test]
fn audit_reports_exact_sequence_when_entry_37_is_modified() {
    // Given
    let home = tempfile::tempdir().unwrap();
    let identity = identity();
    populated(home.path(), &identity, 100);
    let path = home.path().join("audit.jsonl");
    let original = fs::read_to_string(&path).unwrap();
    let changed = original
        .lines()
        .enumerate()
        .map(|(index, line)| {
            if index == 36 {
                line.replace("session-1", "forged-session")
            } else {
                line.to_owned()
            }
        })
        .collect::<Vec<_>>()
        .join("\n");
    fs::write(path, format!("{changed}\n")).unwrap();
    let audit = Audit::open(home.path(), &identity, NonZeroU64::MIN).unwrap();
    // When
    let failure = audit.verify().unwrap_err();
    // Then
    assert!(matches!(
        failure,
        AuditError::Verify {
            seq: 37,
            reason: VerifyReason::SignatureInvalid
        }
    ));
}

#[test]
fn audit_reports_missing_sequence_when_an_entry_is_deleted() {
    // Given
    let home = tempfile::tempdir().unwrap();
    let identity = identity();
    populated(home.path(), &identity, 40);
    let path = home.path().join("audit.jsonl");
    let original = fs::read_to_string(&path).unwrap();
    let mut lines: Vec<_> = original.lines().collect();
    lines.remove(36);
    fs::write(path, format!("{}\n", lines.join("\n"))).unwrap();
    let audit = Audit::open(home.path(), &identity, NonZeroU64::MIN).unwrap();
    // When
    let failure = audit.verify().unwrap_err();
    // Then
    assert!(matches!(
        failure,
        AuditError::Verify {
            seq: 38,
            reason: VerifyReason::SequenceGap
        }
    ));
}

#[test]
fn audit_reports_first_displaced_sequence_when_entries_are_reordered() {
    // Given
    let home = tempfile::tempdir().unwrap();
    let identity = identity();
    populated(home.path(), &identity, 40);
    let path = home.path().join("audit.jsonl");
    let original = fs::read_to_string(&path).unwrap();
    let mut lines: Vec<_> = original.lines().collect();
    lines.swap(36, 37);
    fs::write(path, format!("{}\n", lines.join("\n"))).unwrap();
    let audit = Audit::open(home.path(), &identity, NonZeroU64::MIN).unwrap();
    // When
    let failure = audit.verify().unwrap_err();
    // Then
    assert!(matches!(
        failure,
        AuditError::Verify {
            seq: 38,
            reason: VerifyReason::SequenceGap
        }
    ));
}

#[test]
fn audit_keeps_cross_file_chain_when_rotation_limit_is_reached() {
    // Given
    let home = tempfile::tempdir().unwrap();
    let identity = identity();
    let guard = WriterLock::acquire(home.path()).unwrap();
    let audit = Audit::open(home.path(), &identity, NonZeroU64::MIN).unwrap();
    for _ in 0..12 {
        audit.append(&guard, &record()).unwrap();
    }
    // When
    let summary = audit.verify().unwrap();
    // Then
    assert_eq!(summary.entries, 12);
    assert_eq!(summary.files, 12);
    assert!(home.path().join("audit-11.jsonl").exists());
}

#[test]
fn audit_reports_sequence_when_cross_file_link_is_broken() {
    // Given
    let home = tempfile::tempdir().unwrap();
    let identity = identity();
    let guard = WriterLock::acquire(home.path()).unwrap();
    let audit = Audit::open(home.path(), &identity, NonZeroU64::MIN).unwrap();
    audit.append(&guard, &record()).unwrap();
    audit.append(&guard, &record()).unwrap();
    let path = home.path().join("audit-1.jsonl");
    let mut entry: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    entry["prev_hash"] = "00".repeat(32).into();
    fs::write(path, format!("{entry}\n")).unwrap();
    // When
    let failure = audit.verify().unwrap_err();
    // Then
    assert!(matches!(
        failure,
        AuditError::Verify {
            seq: 2,
            reason: VerifyReason::PreviousHashMismatch
        }
    ));
}

#[test]
fn audit_refuses_append_when_guard_belongs_to_another_home() {
    // Given
    let home = tempfile::tempdir().unwrap();
    let other = tempfile::tempdir().unwrap();
    let identity = identity();
    let guard = WriterLock::acquire(other.path()).unwrap();
    let audit = Audit::open(home.path(), &identity, NonZeroU64::MIN).unwrap();
    // When
    let result = audit.append(&guard, &record());
    // Then
    assert!(matches!(result, Err(AuditError::NotWriter)));
}

#[test]
fn writer_epoch_increments_when_lock_is_reacquired() {
    // Given
    let home = tempfile::tempdir().unwrap();
    let first = WriterLock::acquire(home.path()).unwrap();
    let epoch = first.epoch();
    drop(first);
    // When
    let second = WriterLock::acquire(home.path()).unwrap();
    // Then
    assert_eq!(second.epoch(), epoch + 1);
}

#[test]
fn audit_reports_malformed_sequence_when_extra_field_is_injected() {
    // Given
    let home = tempfile::tempdir().unwrap();
    let identity = identity();
    populated(home.path(), &identity, 3);
    let path = home.path().join("audit.jsonl");
    let original = fs::read_to_string(&path).unwrap();
    let mut lines: Vec<String> = original.lines().map(str::to_owned).collect();
    let first = lines[0].strip_suffix('}').unwrap();
    lines[0] = format!("{first},\"extra\":\"x\"}}");
    fs::write(path, format!("{}\n", lines.join("\n"))).unwrap();
    let audit = Audit::open(home.path(), &identity, NonZeroU64::MIN).unwrap();
    // When
    let failure = audit.verify().unwrap_err();
    // Then
    assert!(matches!(
        failure,
        AuditError::Verify {
            seq: 1,
            reason: VerifyReason::Malformed
        }
    ));
}

#[test]
fn audit_reports_malformed_sequence_when_line_is_truncated() {
    // Given
    let home = tempfile::tempdir().unwrap();
    let identity = identity();
    populated(home.path(), &identity, 3);
    let path = home.path().join("audit.jsonl");
    let original = fs::read_to_string(&path).unwrap();
    let mut lines: Vec<_> = original.lines().collect();
    lines[1] = "{not json";
    fs::write(path, format!("{}\n", lines.join("\n"))).unwrap();
    let audit = Audit::open(home.path(), &identity, NonZeroU64::MIN).unwrap();
    // When
    let failure = audit.verify().unwrap_err();
    // Then
    assert!(matches!(
        failure,
        AuditError::Verify {
            seq: 2,
            reason: VerifyReason::Malformed
        }
    ));
}

#[test]
fn audit_reports_gap_when_rotated_file_is_deleted() {
    // Given
    let home = tempfile::tempdir().unwrap();
    let identity = identity();
    let guard = WriterLock::acquire(home.path()).unwrap();
    let audit = Audit::open(home.path(), &identity, NonZeroU64::MIN).unwrap();
    for _ in 0..3 {
        audit.append(&guard, &record()).unwrap();
    }
    fs::remove_file(home.path().join("audit-1.jsonl")).unwrap();
    // When
    let failure = audit.verify().unwrap_err();
    // Then
    assert!(matches!(failure, AuditError::Verify { .. }));
}

#[test]
fn writer_lock_child() {
    let Some(home) = std::env::var_os("KEYFERRYX_AUDIT_LOCK_CHILD") else {
        return;
    };
    // Given: parent holds the lock before spawning this process.
    // When
    let result = WriterLock::acquire(Path::new(&home));
    // Then
    assert!(matches!(result, Err(AuditError::Busy)));
}

#[test]
fn writer_lock_is_busy_when_another_process_holds_it() {
    // Given
    let home = tempfile::tempdir().unwrap();
    let _guard = WriterLock::acquire(home.path()).unwrap();
    // When
    let child = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "writer_lock_child", "--nocapture"])
        .env("KEYFERRYX_AUDIT_LOCK_CHILD", home.path())
        .output()
        .unwrap();
    // Then
    assert!(
        child.status.success(),
        "{}{}",
        String::from_utf8_lossy(&child.stdout),
        String::from_utf8_lossy(&child.stderr)
    );
}
