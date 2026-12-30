//! Section E: Audit tamper detection (1-byte, prev_hash, truncation, deletion) and writer lock.

use std::fs;
use std::num::NonZeroU64;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use keyferryx_core::audit::{Audit, AuditError, Event, Record, VerifyReason, WriterLock};
use keyferryx_core::identity::{load_for_broker, DeviceId, Identity, IdentityStore, MemoryStore};
use keyferryx_core::service::owner::ItemInput;
use keyferryx_core::service::{Broker, BrokerConfig, BrokerError};
use keyferryx_core::store::ItemKind;

use super::canary::{assert_home_clean, assert_no_canary, CANARY};
use super::harness::accepting;

fn test_identity() -> Identity {
    load_for_broker(&MemoryStore::default(), DeviceId::new()).expect("test identity")
}

fn seed_audit(home: &Path, identity: &Identity, count: u64) {
    let guard = WriterLock::acquire(home).expect("acquire lock");
    let audit = Audit::open(home, identity, NonZeroU64::new(u64::MAX).expect("nonzero"))
        .expect("open audit");
    for idx in 0..count {
        audit
            .append(
                &guard,
                &Record {
                    event: Event::LeaseIssued,
                    principal: format!("agent:sec-{idx}"),
                    item_id: Some("item-1".to_owned()),
                    lease_id: Some(format!("lease-{idx}")),
                    purpose_kind: Some("exec".to_owned()),
                    approver: None,
                    denial_reason: None,
                },
            )
            .expect("append audit entry");
    }
}

#[test]
fn audit_detects_one_byte_tamper_prev_hash_tamper_truncation_and_middle_deletion() {
    let identity = test_identity();

    // Case 1: 1-byte field tamper at entry 5 -> SignatureInvalid at exact seq 5.
    let h1 = tempfile::tempdir().expect("tempdir");
    seed_audit(h1.path(), &identity, 10);
    let path1 = h1.path().join("audit.jsonl");
    let lines1: Vec<String> = fs::read_to_string(&path1)
        .expect("read")
        .lines()
        .enumerate()
        .map(|(i, line)| {
            if i == 4 {
                line.replacen("agent:sec-4", "agent:sec-X", 1)
            } else {
                line.to_owned()
            }
        })
        .collect();
    fs::write(&path1, format!("{}\n", lines1.join("\n"))).expect("write");
    let err1 = Audit::open(h1.path(), &identity, NonZeroU64::MIN)
        .expect("open")
        .verify()
        .expect_err("tampered entry 5 must fail");
    assert!(matches!(
        err1,
        AuditError::Verify {
            seq: 5,
            reason: VerifyReason::SignatureInvalid
        }
    ));

    // Case 2: prev_hash tamper at entry 6 -> PreviousHashMismatch at exact seq 6.
    let h2 = tempfile::tempdir().expect("tempdir");
    seed_audit(h2.path(), &identity, 10);
    let path2 = h2.path().join("audit.jsonl");
    let lines2: Vec<String> = fs::read_to_string(&path2)
        .expect("read")
        .lines()
        .enumerate()
        .map(|(i, line)| {
            if i == 5 {
                let mut val: serde_json::Value = serde_json::from_str(line).expect("json");
                val["prev_hash"] = serde_json::Value::String("ff".repeat(32));
                val.to_string()
            } else {
                line.to_owned()
            }
        })
        .collect();
    fs::write(&path2, format!("{}\n", lines2.join("\n"))).expect("write");
    let err2 = Audit::open(h2.path(), &identity, NonZeroU64::MIN)
        .expect("open")
        .verify()
        .expect_err("prev_hash tamper must fail");
    assert!(matches!(
        err2,
        AuditError::Verify {
            seq: 6,
            reason: VerifyReason::PreviousHashMismatch
        }
    ));

    // Case 3: tail truncation -> Malformed at exact last seq (10).
    let h3 = tempfile::tempdir().expect("tempdir");
    seed_audit(h3.path(), &identity, 10);
    let path3 = h3.path().join("audit.jsonl");
    let text3 = fs::read_to_string(&path3).expect("read");
    fs::write(&path3, &text3[..text3.len() - 12]).expect("truncate");
    let err3 = Audit::open(h3.path(), &identity, NonZeroU64::MIN)
        .expect("open")
        .verify()
        .expect_err("truncated tail must fail");
    assert!(matches!(
        err3,
        AuditError::Verify {
            seq: 10,
            reason: VerifyReason::Malformed
        }
    ));

    // Case 4: middle deletion (entry 4 removed) -> SequenceGap at exact seq 5.
    let h4 = tempfile::tempdir().expect("tempdir");
    seed_audit(h4.path(), &identity, 10);
    let path4 = h4.path().join("audit.jsonl");
    let mut lines4: Vec<String> = fs::read_to_string(&path4)
        .expect("read")
        .lines()
        .map(str::to_owned)
        .collect();
    lines4.remove(3);
    fs::write(&path4, format!("{}\n", lines4.join("\n"))).expect("write");
    let err4 = Audit::open(h4.path(), &identity, NonZeroU64::MIN)
        .expect("open")
        .verify()
        .expect_err("middle deletion must fail");
    assert!(matches!(
        err4,
        AuditError::Verify {
            seq: 5,
            reason: VerifyReason::SequenceGap
        }
    ));
}

#[tokio::test]
async fn concurrent_broker_fails_with_broker_busy_and_handover_increments_epoch() {
    // Given: a running broker holding broker.lock in a temp home.
    let home = tempfile::tempdir().expect("tempdir");
    let device = DeviceId::new();
    let store: Arc<dyn IdentityStore + Send + Sync> = Arc::new(MemoryStore::default());
    let make_config = || {
        BrokerConfig::new(home.path().to_path_buf(), device, Arc::clone(&store))
            .approval_timeout(Duration::from_millis(200))
            .presence_timeout(Duration::from_millis(200))
            .machine_id("sec-machine".to_owned())
    };
    let first = Broker::start(make_config(), accepting()).expect("start first broker");
    let first_epoch = first.writer_epoch();
    first
        .owner_item_add(&ItemInput {
            id: None,
            kind: ItemKind::ApiKey,
            title: "lock-canary".to_owned(),
            username: None,
            secret: CANARY.to_owned(),
            origin: None,
            tags: Vec::new(),
        })
        .expect("add item");

    // When: a second broker attempts to start on the same home while the first holds the lock.
    let err = Broker::start(make_config(), accepting()).expect_err("second broker must fail");
    // Then: second broker is refused with BrokerError::Busy (BROKER_BUSY).
    assert!(matches!(err, BrokerError::Busy));
    assert_eq!(keyferryx_core::service::error_code(&err), "BROKER_BUSY");
    assert_no_canary("busy error", err.to_string().as_bytes());

    // And after clean shutdown, successor starts with writer_epoch + 1 and valid audit chain.
    first.shutdown().await.expect("first shutdown");
    let second = Broker::start(make_config(), accepting()).expect("start successor broker");
    assert_eq!(second.writer_epoch(), first_epoch + 1);
    let verified = second
        .owner_audit_verify()
        .expect("audit verifies across handover");
    assert!(verified.entries >= 3);
    second.shutdown().await.expect("second shutdown");
    assert_home_clean(home.path());
}
