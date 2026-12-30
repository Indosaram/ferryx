use std::{fs, num::NonZeroU64, path::Path, process::Command};

use keyferryx_core::{
    audit::{
        parse_stats_window, Audit, AuditError, CountEntry, Event, Record, VerifyReason, WriterLock,
    },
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
        denial_reason: None,
    }
}

fn event(event: Event, principal: &str, item: Option<&str>, reason: Option<&str>) -> Record {
    Record {
        event,
        principal: principal.to_owned(),
        item_id: item.map(str::to_owned),
        lease_id: None,
        purpose_kind: reason.map(str::to_owned),
        approver: None,
        denial_reason: None,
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

#[test]
fn stats_count_events_only_inside_the_window() {
    // Given: approvals, denials with distinct reasons, leases, and revocations across windows.
    let home = tempfile::tempdir().unwrap();
    let id = identity();
    let guard = WriterLock::acquire(home.path()).unwrap();
    let audit = Audit::open(home.path(), &id, NonZeroU64::new(u64::MAX).unwrap()).unwrap();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let recent = now.saturating_sub(60);
    let old = now.saturating_sub(7_200);
    let mut policy_denied = event(Event::LeaseDenied, "agent-a", Some("item-1"), None);
    policy_denied.denial_reason = Some("policy_deny".into());
    let mut host_denied = event(Event::LeaseDenied, "agent-b", Some("item-2"), None);
    host_denied.denial_reason = Some("host_mismatch".into());
    let mut lease_active = event(Event::LeaseIssued, "agent-a", Some("item-1"), None);
    lease_active.lease_id = Some("lease-active-KFX-CANARY-7f3a9".into());
    let mut lease_done = event(Event::LeaseIssued, "agent-a", Some("item-1"), None);
    lease_done.lease_id = Some("lease-used".into());
    let mut lease_use = event(Event::LeaseUsed, "agent-a", Some("item-1"), None);
    lease_use.lease_id = Some("lease-used".into());
    let mut old_lease = event(Event::LeaseIssued, "old-agent", Some("old-item"), None);
    old_lease.lease_id = Some("lease-old".into());
    let mut approved = event(Event::Approved, "agent-a", None, None);
    approved.approver = Some("KFX-CANARY-7f3a9".into());
    let mut fixture = vec![
        (recent, approved),
        (recent, lease_active),
        (recent, lease_done),
        (recent, lease_use),
        (recent, policy_denied),
        (recent, host_denied),
        (recent, event(Event::Revoked, "agent-b", None, None)),
        (old, old_lease),
        (
            old,
            event(
                Event::LeaseDenied,
                "old-agent",
                Some("old-item"),
                Some("old-reason"),
            ),
        ),
    ];
    fixture.sort_by_key(|(ts, _)| *ts);
    for (ts, record) in fixture {
        audit.append_at(&guard, ts, &record).unwrap();
    }
    // When
    let stats = audit.stats(3_600).unwrap();
    let serialized = serde_json::to_string(&stats).unwrap();
    // Then
    assert_eq!(stats.window_seconds, 3_600);
    assert_eq!(stats.total_events, 7);
    assert_eq!(stats.approvals, 1);
    assert_eq!(stats.denials, 2);
    assert_eq!(stats.revocations, 1);
    assert_eq!(stats.active_leases_issued, 1);
    assert_eq!(stats.denials_by_reason["policy_deny"], 1);
    assert_eq!(stats.denials_by_reason["host_mismatch"], 1);
    assert!(!stats.denials_by_reason.contains_key("old-reason"));
    assert_eq!(stats.top_principals[0].key, "agent-a");
    assert_eq!(stats.top_items[0].key, "item-1");
    assert_eq!(stats.machines, 1);
    assert!(stats.chain_verified);
    assert!(!serialized.contains("KFX-CANARY-7f3a9"));
}

#[test]
fn stats_ranks_top_counts_by_count_then_key() {
    // Given: equal counts for two principals and a higher count for a third.
    let home = tempfile::tempdir().unwrap();
    let id = identity();
    let guard = WriterLock::acquire(home.path()).unwrap();
    let audit = Audit::open(home.path(), &id, NonZeroU64::new(u64::MAX).unwrap()).unwrap();
    for (principal, item) in [
        ("z", "item-b"),
        ("a", "item-a"),
        ("top", "item-b"),
        ("top", "item-a"),
        ("top", "item-a"),
    ] {
        let mut record = event(Event::Approved, principal, Some(item), None);
        record.approver = Some("KFX-CANARY-7f3a9".into());
        audit.append(&guard, &record).unwrap();
    }
    // When
    let stats = audit.stats(3_600).unwrap();
    // Then
    assert_eq!(
        stats.top_principals,
        vec![
            CountEntry {
                key: "top".into(),
                count: 3,
            },
            CountEntry {
                key: "a".into(),
                count: 1,
            },
            CountEntry {
                key: "z".into(),
                count: 1,
            },
        ]
    );
    assert_eq!(
        stats.top_items,
        vec![
            CountEntry {
                key: "item-a".into(),
                count: 3,
            },
            CountEntry {
                key: "item-b".into(),
                count: 2,
            },
        ]
    );
    assert!(!serde_json::to_string(&stats)
        .unwrap()
        .contains("KFX-CANARY-7f3a9"));
}

#[test]
fn audit_stats_rejects_tampered_chain() {
    // Given: a valid chain with one event, then tamper with the signed principal.
    let home = tempfile::tempdir().unwrap();
    let id = identity();
    populated(home.path(), &id, 1);
    let path = home.path().join("audit.jsonl");
    let original = fs::read_to_string(&path).unwrap();
    fs::write(path, original.replace("session-1", "forged-session")).unwrap();
    let audit = Audit::open(home.path(), &id, NonZeroU64::MIN).unwrap();
    // When
    let result = audit.stats(3_600);
    // Then
    assert!(matches!(
        result,
        Err(AuditError::Verify {
            seq: 1,
            reason: VerifyReason::SignatureInvalid
        })
    ));
}

#[test]
fn stats_report_zero_counts_for_an_empty_chain() {
    // Given an empty audit home.
    let home = tempfile::tempdir().unwrap();
    let id = identity();
    let audit = Audit::open(home.path(), &id, NonZeroU64::new(u64::MAX).unwrap()).unwrap();
    // When
    let stats = audit.stats(3_600).unwrap();
    // Then
    assert_eq!(stats.total_events, 0);
    assert!(stats.denials_by_reason.is_empty());
    assert!(stats.top_principals.is_empty());
    assert!(stats.top_items.is_empty());
    assert_eq!(stats.machines, 0);
    assert!(stats.chain_verified);
}

#[test]
fn stats_reject_an_invalid_window() {
    // Given an unsupported duration string.
    // When
    let result = parse_stats_window("24x");
    // Then
    assert!(result.is_err());
}

#[test]
fn stats_parse_the_supported_duration_forms() {
    // Given the documented duration forms.
    // When / Then
    assert_eq!(parse_stats_window("1h"), Ok(3_600));
    assert_eq!(parse_stats_window("7d"), Ok(604_800));
    assert_eq!(parse_stats_window("30d"), Ok(2_592_000));
    assert_eq!(parse_stats_window("120"), Ok(120));
}
