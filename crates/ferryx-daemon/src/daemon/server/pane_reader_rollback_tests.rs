use super::*;

#[tokio::test]
async fn pane_liveness_reader_rollback_relinquishes_before_predecessor_resume() {
    let (release, released) = tokio::sync::oneshot::channel();
    let (entered, started) = tokio::sync::oneshot::channel();
    let relinquished = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let reader_state = relinquished.clone();
    let abort_state = relinquished.clone();
    let rollback = rollback_transferred_readers(
        async move {
            entered.send(()).unwrap();
            released.await.unwrap();
            reader_state.store(true, std::sync::atomic::Ordering::Release);
            Ok(())
        },
        move || async move {
            assert!(abort_state.load(std::sync::atomic::Ordering::Acquire));
            Ok(DaemonResponse::AbortHandoverOk)
        },
        || async { Ok(None) },
    );
    let trigger = async move {
        started.await.unwrap();
        release.send(()).unwrap();
    };
    let (result, ()) = tokio::time::timeout(Duration::from_secs(1), async {
        tokio::join!(rollback, trigger)
    })
    .await
    .unwrap();
    result.unwrap();
    assert!(relinquished.load(std::sync::atomic::Ordering::Acquire));
}

#[tokio::test]
async fn failed_commit_rollback_tells_the_predecessor_to_resume_after_relinquishing() {
    let steps = std::sync::Mutex::new(Vec::new());
    release_after_unconfirmed_commit(
        async {
            steps.lock().unwrap().push("relinquish");
            Ok(())
        },
        || async {
            steps.lock().unwrap().push("abort");
            Ok(DaemonResponse::AbortHandoverOk)
        },
    )
    .await
    .unwrap();
    assert_eq!(*steps.lock().unwrap(), ["relinquish", "abort"]);
}

#[tokio::test]
async fn failed_commit_rollback_keeps_the_predecessor_frozen_when_relinquish_fails() {
    let result = release_after_unconfirmed_commit(
        async { Err("reader still owns handle".into()) },
        || async { panic!("predecessor must remain frozen") },
    )
    .await;
    assert!(result.is_err());
}

#[tokio::test]
async fn pane_liveness_reader_rollback_failed_relinquish_never_sends_abort() {
    let result = rollback_transferred_readers(
        async { Err("reader still owns handle".into()) },
        || async { panic!("predecessor must remain frozen") },
        || async { Ok(None) },
    )
    .await;
    assert!(result.is_err());
}

#[tokio::test]
async fn pane_liveness_reader_rollback_ambiguous_abort_never_confirms_resume() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("undecided.sock");
    let result = rollback_transferred_readers(
        async { Ok(()) },
        || async { Err("abort delivery ambiguous".into()) },
        || async { HandoverManager::recorded_decision(&path) },
    )
    .await;
    assert!(result.is_err());
}

#[tokio::test]
async fn pane_liveness_reader_rollback_decided_ambiguous_reads_recorded_abort() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("legacy.sock");
    let identity = path.to_string_lossy().into_owned();
    let mut transaction = super::super::handover_transaction::HandoverTransaction::new_simple(
        &identity, &identity, 1, 1, 2, 2, &identity,
    );
    transaction.rollback_reason = Some("abort".into());
    std::fs::write(
        path.with_extension("transaction"),
        serde_json::to_vec(&transaction).unwrap(),
    )
    .unwrap();
    rollback_transferred_readers(
        async { Ok(()) },
        || async { Err("lost ACK".into()) },
        || async { HandoverManager::recorded_decision(&path) },
    )
    .await
    .unwrap();
}
