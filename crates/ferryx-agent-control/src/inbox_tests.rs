use super::inbox::*;
use base64::{engine::general_purpose::STANDARD, Engine as _};
use ferryx_remote_core::companion_state::{CompanionState, CompanionStateStore};
use sha2::{Digest, Sha256};
use std::{
    sync::{Arc, Barrier},
    time::Duration,
};

fn fixture() -> (tempfile::TempDir, InboxStore) {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(CompanionStateStore::open(dir.path().join("state.json")).unwrap());
    (dir, InboxStore::new(store))
}

fn ask(id: &str) -> OpenAskRequest {
    OpenAskRequest {
        request_id: id.into(),
        session_id: "session".into(),
        kind: InboxKind::Question,
        question: "Continue?".into(),
        options: vec!["Yes".into(), "No".into()],
        blocking: true,
        replace_key: None,
    }
}

fn answer() -> AnswerPayload {
    AnswerPayload {
        answer: Some("Yes".into()),
        sealed_payload: None,
    }
}

fn secret(id: &str) -> OpenAskRequest {
    OpenAskRequest {
        kind: InboxKind::SecretRequest {
            secret_name: "TOKEN".into(),
            ephemeral_pubkey_b64: STANDARD.encode([7; 32]),
            machine_attach_pubkey_b64: STANDARD.encode([9; 32]),
        },
        ..ask(id)
    }
}

fn sealed(id: &str) -> AnswerPayload {
    AnswerPayload {
        answer: None,
        sealed_payload: Some(SealedSecretEnvelope {
            version: 1,
            sender_ephemeral_pubkey_b64: STANDARD.encode([8; 32]),
            nonce_b64: STANDARD.encode([1; 24]),
            ciphertext_b64: STANDARD.encode([2; 32]),
            aad_sha256: format!(
                "{:x}",
                Sha256::digest(canonical_secret_aad(&[9; 32], id, "TOKEN"))
            ),
        }),
    }
}

#[test]
fn blocking_and_idle_requests_preserve_delivery_mode() {
    let (_dir, inbox) = fixture();
    for blocking in [true, false] {
        let mut req = ask(if blocking { "blocking" } else { "idle" });
        req.blocking = blocking;
        req.replace_key = Some(req.request_id.clone());
        let item = inbox.open_ask(req, 10).unwrap();
        assert_eq!(item.blocking, blocking);
        inbox
            .answer_ask(&item.item_id, "answer", answer(), 11)
            .unwrap();
        assert_eq!(
            inbox.get(&item.item_id).unwrap().delivery_channel,
            if blocking {
                None
            } else {
                Some(DeliveryChannel::IdleMailbox)
            }
        );
    }
}

#[test]
fn open_request_replay_and_repeat_collapse_survive_restart() {
    let (dir, inbox) = fixture();
    let first = inbox.open_ask(ask("first"), 10).unwrap();
    let repeated = inbox.open_ask(ask("repeat"), 11).unwrap();
    assert_eq!(first.item_id, repeated.item_id);
    assert_eq!(repeated.repeat_count, 2);
    assert_eq!(repeated.last_repeated_at_ms, Some(11));
    let reopened = InboxStore::new(Arc::new(
        CompanionStateStore::open(dir.path().join("state.json")).unwrap(),
    ));
    let replayed = reopened.open_ask(ask("repeat"), 12).unwrap();
    assert_eq!(replayed.repeat_count, 2);
    assert_eq!(replayed.item_id, first.item_id);
    let mut distinct = ask("distinct");
    distinct.options.push("Later".into());
    assert_ne!(
        reopened.open_ask(distinct, 13).unwrap().item_id,
        first.item_id
    );
    reopened
        .answer_ask(&first.item_id, "answer", answer(), 14)
        .unwrap();
    assert_ne!(
        reopened.open_ask(ask("after"), 15).unwrap().item_id,
        first.item_id
    );
}

#[test]
fn replace_key_supersedes_only_open_item_in_session() {
    let (_dir, inbox) = fixture();
    let mut req = ask("first");
    req.replace_key = Some("approval".into());
    let first = inbox.open_ask(req.clone(), 1).unwrap();
    let mut wake = inbox.subscribe(&first.item_id);
    req.request_id = "second".into();
    let second = inbox.open_ask(req, 2).unwrap();
    assert_eq!(
        inbox.get(&first.item_id).unwrap().status,
        InboxStatus::Replaced {
            by_item_id: second.item_id
        }
    );
    assert!(wake.has_changed().unwrap());
    wake.borrow_and_update();
}

#[test]
fn ten_concurrent_responders_have_exactly_one_winner() {
    let (_dir, inbox) = fixture();
    let item = inbox.open_ask(ask("open"), 1).unwrap();
    let barrier = Arc::new(Barrier::new(10));
    let results = std::thread::scope(|scope| {
        let workers: Vec<_> = (0..10)
            .map(|i| {
                let inbox = inbox.clone();
                let barrier = barrier.clone();
                let id = item.item_id.clone();
                scope.spawn(move || {
                    barrier.wait();
                    inbox
                        .answer_ask(&id, &format!("r{i}"), answer(), 2)
                        .unwrap()
                })
            })
            .collect();
        workers
            .into_iter()
            .map(|worker| worker.join().unwrap())
            .collect::<Vec<_>>()
    });
    assert_eq!(
        results
            .iter()
            .filter(|claim| matches!(claim, Claim::Won(_)))
            .count(),
        1
    );
    assert_eq!(
        results
            .iter()
            .filter(|claim| matches!(claim, Claim::AlreadyAnswered))
            .count(),
        9
    );
}

#[test]
fn answer_replay_requires_both_request_id_and_digest() {
    let (_dir, inbox) = fixture();
    let item = inbox.open_ask(ask("open"), 1).unwrap();
    assert!(matches!(
        inbox.answer_ask(&item.item_id, "r1", answer(), 2).unwrap(),
        Claim::Won(_)
    ));
    assert!(matches!(
        inbox.answer_ask(&item.item_id, "r1", answer(), 3).unwrap(),
        Claim::Replayed(_)
    ));
    assert!(matches!(
        inbox.answer_ask(&item.item_id, "r2", answer(), 4).unwrap(),
        Claim::AlreadyAnswered
    ));
    let changed = AnswerPayload {
        answer: Some("No".into()),
        sealed_payload: None,
    };
    assert!(matches!(
        inbox.answer_ask(&item.item_id, "r1", changed, 5).unwrap(),
        Claim::AlreadyAnswered
    ));
    assert_eq!(
        inbox.get(&item.item_id).unwrap().mail_key,
        Some(format!("inbox-answer:{}", item.item_id))
    );
}

#[test]
fn stdout_and_mailbox_race_cannot_claim_alternate_channels() {
    let (_dir, inbox) = fixture();
    let item = inbox.open_ask(ask("open"), 1).unwrap();
    inbox.answer_ask(&item.item_id, "r", answer(), 2).unwrap();
    let barrier = Arc::new(Barrier::new(2));
    let results = std::thread::scope(|scope| {
        let workers: Vec<_> = [
            DeliveryChannel::BlockingCliStdout,
            DeliveryChannel::IdleMailbox,
        ]
        .into_iter()
        .map(|channel| {
            let inbox = inbox.clone();
            let barrier = barrier.clone();
            let id = item.item_id.clone();
            scope.spawn(move || {
                barrier.wait();
                inbox.claim_delivery_channel(&id, channel)
            })
        })
        .collect();
        workers
            .into_iter()
            .map(|worker| worker.join().unwrap())
            .collect::<Vec<_>>()
    });
    assert_eq!(results.iter().filter(|result| result.is_ok()).count(), 1);
    assert_eq!(
        results
            .iter()
            .filter(|result| matches!(result, Err(InboxError::DeliveryChannelClaimed)))
            .count(),
        1
    );
    let selected = inbox.get(&item.item_id).unwrap().delivery_channel;
    inbox.mark_caller_detached(&item.item_id, 3).unwrap();
    assert_eq!(inbox.get(&item.item_id).unwrap().delivery_channel, selected);
}

#[test]
fn detached_question_selects_mailbox_upon_answer() {
    let (_dir, inbox) = fixture();
    let item = inbox.open_ask(ask("open"), 1).unwrap();
    inbox.mark_caller_detached(&item.item_id, 2).unwrap();
    inbox.answer_ask(&item.item_id, "r", answer(), 3).unwrap();
    assert_eq!(
        inbox.get(&item.item_id).unwrap().delivery_channel,
        Some(DeliveryChannel::IdleMailbox)
    );
    assert!(matches!(
        inbox.claim_delivery_channel(&item.item_id, DeliveryChannel::BlockingCliStdout),
        Err(InboxError::DeliveryChannelClaimed)
    ));
}

#[test]
fn secrets_refuse_plaintext_bad_aad_and_mailbox() {
    let (_dir, inbox) = fixture();
    let item = inbox.open_ask(secret("open"), 1).unwrap();
    assert!(matches!(
        inbox.answer_ask(&item.item_id, "r", answer(), 2),
        Err(InboxError::InvalidRequest)
    ));
    assert!(matches!(
        inbox.answer_ask(&item.item_id, "r", sealed("another-item"), 2),
        Err(InboxError::AadMismatch)
    ));
    assert!(matches!(
        inbox.claim_delivery_channel(&item.item_id, DeliveryChannel::IdleMailbox),
        Err(InboxError::SecretMailForbidden)
    ));
    inbox
        .answer_ask(&item.item_id, "r", sealed(&item.item_id), 3)
        .unwrap();
    let stored = inbox.get(&item.item_id).unwrap();
    assert_eq!(
        stored.delivery_channel,
        Some(DeliveryChannel::SecretCliOnly)
    );
    assert!(stored.mail_key.is_none());
    assert!(stored.answer_record.unwrap().answer.is_none());
}

#[test]
fn secret_disconnect_expires_without_answer_or_mail() {
    let (_dir, inbox) = fixture();
    let item = inbox.open_ask(secret("open"), 1).unwrap();
    inbox.mark_caller_detached(&item.item_id, 2).unwrap();
    assert_eq!(
        inbox.get(&item.item_id).unwrap().status,
        InboxStatus::ExpiredCallerGone
    );
    assert!(matches!(
        inbox
            .answer_ask(&item.item_id, "r", sealed(&item.item_id), 3)
            .unwrap(),
        Claim::AlreadyAnswered
    ));
    assert!(inbox.get(&item.item_id).unwrap().mail_key.is_none());
}

#[test]
fn canonical_aad_uses_byte_lengths_and_big_endian() {
    let mut expected = b"ferryx-secret-v1\0".to_vec();
    expected.extend_from_slice(&[9; 32]);
    expected.extend_from_slice(&[0, 0, 0, 2, b'i', b'd', 0, 0, 0, 3, b'K', b'E', b'Y']);
    assert_eq!(canonical_secret_aad(&[9; 32], "id", "KEY"), expected);
}

#[test]
fn companion_serialization_preserves_schema_and_bytes_on_reopen() {
    let (dir, inbox) = fixture();
    let item = inbox.open_ask(secret("open"), 1).unwrap();
    inbox
        .answer_ask(&item.item_id, "r", sealed(&item.item_id), 2)
        .unwrap();
    let path = dir.path().join("state.json");
    let bytes = std::fs::read(&path).unwrap();
    let state: CompanionState = serde_json::from_slice(&bytes).unwrap();
    let restored: InboxItem =
        serde_json::from_str(state.inbox_items[&item.item_id].answer.as_ref().unwrap()).unwrap();
    assert!(restored == inbox.get(&item.item_id).unwrap());
    CompanionStateStore::open(path.clone()).unwrap();
    assert_eq!(std::fs::read(path).unwrap(), bytes);
    assert!(state.pending_sends.is_empty());
}

#[test]
fn request_limits_are_checked_before_persistence() {
    let (_dir, inbox) = fixture();
    for req in [
        OpenAskRequest {
            question: "x".repeat(4001),
            ..ask("a")
        },
        OpenAskRequest {
            session_id: String::new(),
            ..ask("b")
        },
        OpenAskRequest {
            options: vec!["x".into(); 13],
            ..ask("c")
        },
        OpenAskRequest {
            options: vec!["x".repeat(201)],
            ..ask("d")
        },
    ] {
        assert!(matches!(
            inbox.open_ask(req, 1),
            Err(InboxError::InvalidRequest)
        ));
    }
}

#[test]
fn question_refuses_sealed_payload_and_answered_cancel() {
    let (_dir, inbox) = fixture();
    let item = inbox.open_ask(ask("open"), 1).unwrap();
    assert!(matches!(
        inbox.answer_ask(&item.item_id, "r", sealed(&item.item_id), 2),
        Err(InboxError::InvalidRequest)
    ));
    inbox.answer_ask(&item.item_id, "r", answer(), 2).unwrap();
    assert!(matches!(
        inbox.cancel_ask(&item.item_id, "cancel", 3),
        Err(InboxError::AlreadyAnswered)
    ));
}

#[tokio::test]
async fn await_answer_observes_answer_racing_initial_snapshot() {
    let (_dir, inbox) = tokio::task::spawn_blocking(fixture).await.unwrap();
    let writer = inbox.clone();
    let item = tokio::task::spawn_blocking(move || writer.open_ask(ask("open"), 1).unwrap())
        .await
        .unwrap();
    let (_cancel, rx) = tokio::sync::oneshot::channel();
    let writer = inbox.clone();
    let id = item.item_id.clone();
    let wait = inbox.await_answer(&item.item_id, rx, Duration::from_secs(5));
    let publish = async move {
        tokio::task::spawn_blocking(move || writer.answer_ask(&id, "r", answer(), 2).unwrap())
            .await
            .unwrap()
    };
    let (result, claim) = tokio::join!(wait, publish);
    assert_eq!(result.unwrap().answer, Some("Yes".into()));
    assert!(matches!(claim, Claim::Won(_)));
}

#[tokio::test]
async fn await_answer_returns_typed_cancel() {
    let (_dir, inbox) = tokio::task::spawn_blocking(fixture).await.unwrap();
    let writer = inbox.clone();
    let item = tokio::task::spawn_blocking(move || {
        let item = writer.open_ask(ask("open"), 1).unwrap();
        writer.cancel_ask(&item.item_id, "cancel", 2).unwrap();
        item
    })
    .await
    .unwrap();
    let (_cancel, rx) = tokio::sync::oneshot::channel();
    assert!(matches!(
        inbox
            .await_answer(&item.item_id, rx, Duration::from_secs(5))
            .await,
        Err(InboxError::Cancelled)
    ));
}

#[tokio::test]
async fn await_answer_returns_typed_replacement() {
    let (_dir, inbox) = tokio::task::spawn_blocking(fixture).await.unwrap();
    let writer = inbox.clone();
    let (first, second) = tokio::task::spawn_blocking(move || {
        let mut req = ask("first");
        req.replace_key = Some("key".into());
        let first = writer.open_ask(req.clone(), 1).unwrap();
        req.request_id = "second".into();
        (first, writer.open_ask(req, 2).unwrap())
    })
    .await
    .unwrap();
    let (_cancel, rx) = tokio::sync::oneshot::channel();
    assert!(
        matches!(inbox.await_answer(&first.item_id, rx, Duration::from_secs(5)).await,
        Err(InboxError::Replaced { by_item_id }) if by_item_id == second.item_id)
    );
}

#[tokio::test]
async fn await_answer_receives_external_cancellation() {
    let (_dir, inbox) = tokio::task::spawn_blocking(fixture).await.unwrap();
    let writer = inbox.clone();
    let item = tokio::task::spawn_blocking(move || writer.open_ask(ask("open"), 1).unwrap())
        .await
        .unwrap();
    let (cancel, rx) = tokio::sync::oneshot::channel();
    cancel.send(()).unwrap();
    assert!(matches!(
        inbox
            .await_answer(&item.item_id, rx, Duration::from_secs(5))
            .await,
        Err(InboxError::Cancelled)
    ));
}

#[test]
fn notification_between_subscription_and_snapshot_is_not_lost() {
    let (_dir, inbox) = fixture();
    let item = inbox.open_ask(ask("open"), 1).unwrap();
    let changes = inbox.subscribe(&item.item_id);
    inbox.answer_ask(&item.item_id, "r", answer(), 2).unwrap();
    assert!(changes.has_changed().unwrap());
    assert_eq!(
        inbox.get(&item.item_id).unwrap().status,
        InboxStatus::Answered
    );
}

#[test]
fn stdout_wake_racing_detach_never_switches_channel() {
    let (_dir, inbox) = fixture();
    let item = inbox.open_ask(ask("open"), 1).unwrap();
    inbox.answer_ask(&item.item_id, "r", answer(), 2).unwrap();
    let barrier = Arc::new(Barrier::new(2));
    std::thread::scope(|scope| {
        let worker = inbox.clone();
        let gate = barrier.clone();
        let id = item.item_id.clone();
        let stdout = scope.spawn(move || {
            gate.wait();
            worker.claim_delivery_channel(&id, DeliveryChannel::BlockingCliStdout)
        });
        let worker = inbox.clone();
        let id = item.item_id.clone();
        let detach = scope.spawn(move || {
            barrier.wait();
            worker.mark_caller_detached(&id, 3).unwrap();
        });
        let claimed = stdout.join().unwrap();
        detach.join().unwrap();
        let stored = inbox.get(&item.item_id).unwrap();
        assert_eq!(
            stored.delivery_channel,
            Some(if claimed.is_ok() {
                DeliveryChannel::BlockingCliStdout
            } else {
                DeliveryChannel::IdleMailbox
            })
        );
    });
}

#[test]
fn collapse_never_crosses_sessions_or_distinct_questions() {
    let (_dir, inbox) = fixture();
    let first = inbox.open_ask(ask("first"), 1).unwrap();
    for req in [
        OpenAskRequest {
            session_id: "other".into(),
            ..ask("other-session")
        },
        OpenAskRequest {
            question: "Stop?".into(),
            ..ask("other-question")
        },
    ] {
        assert_ne!(inbox.open_ask(req, 2).unwrap().item_id, first.item_id);
    }
    let padded = OpenAskRequest {
        options: vec![" Yes ".into(), "No".into()],
        ..ask("padded")
    };
    assert_eq!(inbox.open_ask(padded, 3).unwrap().item_id, first.item_id);
}

#[tokio::test]
async fn ask_user_inbox_restart_persistence_and_timeout_cancel() {
    let (dir, inbox) = fixture();
    let item = inbox
        .open_ask(
            OpenAskRequest {
                request_id: "ask-user-restart".into(),
                session_id: "s-mcp".into(),
                kind: InboxKind::Question,
                question: "Pick target environment?".into(),
                options: vec!["dev".into(), "staging".into(), "prod".into()],
                blocking: true,
                replace_key: None,
            },
            100,
        )
        .unwrap();

    // Simulate daemon restart by reopening CompanionStateStore on the same file.
    let reopened = InboxStore::new(Arc::new(
        CompanionStateStore::open(dir.path().join("state.json")).unwrap(),
    ));
    let persisted = reopened.get(&item.item_id).unwrap();
    assert_eq!(persisted.status, InboxStatus::Open);
    assert_eq!(persisted.options, vec!["dev", "staging", "prod"]);

    // Resolve with option #2 ("staging") after restart.
    let claim = reopened
        .answer_ask(
            &item.item_id,
            "ans-1",
            AnswerPayload {
                answer: Some("staging".into()),
                sealed_payload: None,
            },
            200,
        )
        .unwrap();
    assert!(matches!(claim, Claim::Won(_)));
    let (_tx, cancel) = tokio::sync::oneshot::channel();
    let rec = reopened
        // A bound the answered item never meets: it answers at once, and only a missing answer
        // would wait it out (a short bound raced the read under load on Windows).
        .await_answer(&item.item_id, cancel, Duration::from_secs(30))
        .await
        .unwrap();
    assert_eq!(rec.answer.as_deref(), Some("staging"));

    // Timeout returns InboxError::Timeout.
    let slow = reopened
        .open_ask(
            OpenAskRequest {
                request_id: "ask-user-timeout".into(),
                session_id: "s-mcp".into(),
                kind: InboxKind::Question,
                question: "Will time out?".into(),
                options: vec!["A".into(), "B".into()],
                blocking: true,
                replace_key: None,
            },
            300,
        )
        .unwrap();
    let (_tx2, cancel2) = tokio::sync::oneshot::channel();
    let timeout_err = reopened
        .await_answer(&slow.item_id, cancel2, Duration::from_millis(25))
        .await
        .err()
        .expect("timed-out ask should return InboxError::Timeout");
    assert!(matches!(timeout_err, InboxError::Timeout));

    // Cancel transitions open ask to Cancelled and unblocks waiters with InboxError::Cancelled.
    reopened.cancel_ask(&slow.item_id, "cancel-1", 400).unwrap();
    assert_eq!(
        reopened.get(&slow.item_id).unwrap().status,
        InboxStatus::Cancelled
    );
    let (_tx3, cancel3) = tokio::sync::oneshot::channel();
    let cancel_err = reopened
        // As above: a cancelled item answers before any timer.
        .await_answer(&slow.item_id, cancel3, Duration::from_secs(30))
        .await
        .err()
        .expect("cancelled ask should return InboxError::Cancelled");
    assert!(matches!(cancel_err, InboxError::Cancelled));
}
