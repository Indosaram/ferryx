use ferryx_daemon::daemon::pane_continuity::records::{PaneRecorder, SpawnedPane};
use ferryx_daemon::daemon::pane_continuity::store::{PaneContinuityStore, PaneState};
use ferryx_daemon::daemon::role_panes::RolePanes;
use std::sync::Arc;

fn make_pane(
    session_id: &str,
    workspace_id: &str,
) -> ferryx_daemon::daemon::pane_continuity::store::PaneRecord {
    SpawnedPane {
        session_id,
        workspace_id,
        worktree: None,
        cwd: "/tmp".into(),
        size: (80, 24),
        client_request_id: "req-batch",
        account_id: None,
        shell: None,
        startup: None,
        pid: None,
        restore: None,
    }
    .into_record()
}

#[tokio::test]
async fn batched_closing_many_commits_twice_and_handles_partial_failure_and_concurrent_exit() {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(PaneContinuityStore::load(dir.path()));
    let recorder = Arc::new(PaneRecorder::new(
        Arc::clone(&store),
        RolePanes::beside(&dir.path().join("pane-continuity.json")),
    ));

    let total = 25usize;
    let mut ids = Vec::with_capacity(total);
    for i in 0..total {
        let id = format!("pane-batch-{i:02}");
        recorder.stage(make_pane(&id, "ws-batch"));
        ids.push(id);
    }
    recorder.flush_blocking().unwrap();

    let changes = recorder.subscribe();
    let gen_before = *changes.borrow();

    let recorder_for_exit = Arc::clone(&recorder);
    let items: Vec<(String, usize)> = ids
        .iter()
        .cloned()
        .enumerate()
        .map(|(i, id)| (id, i))
        .collect();
    let outcomes = recorder
        .closing_many(
            items,
            8,
            move |id, idx| {
                let recorder_for_exit = Arc::clone(&recorder_for_exit);
                async move {
                    if idx == 24 {
                        // Process ends while `Closing` is in flight, and close returns Err (alive=true).
                        recorder_for_exit.process_ended(&id, Some(42), false).await;
                        return Err("simulated close error after exit");
                    }
                    if idx >= 20 {
                        return Err("simulated close failure");
                    }
                    Ok(())
                }
            },
            |res| res.is_err(),
        )
        .await
        .unwrap();

    assert_eq!(outcomes.len(), total);
    for (idx, (id, res)) in outcomes.iter().enumerate() {
        assert_eq!(id, &ids[idx]);
        if idx < 20 {
            assert!(res.as_ref().unwrap().is_ok());
        } else {
            assert!(res.as_ref().unwrap().is_err());
        }
    }

    let gen_after = *changes.borrow();
    // 1 commit for begin_closing_many + 1 commit for settle_closing_many (+ at most 2 ticks from process_ended).
    assert!(
        gen_after - gen_before <= 5,
        "batched close must avoid per-pane commits (saw {} ticks for {total} panes)",
        gen_after - gen_before
    );

    // Reload from disk to confirm durable state.
    let reloaded = PaneContinuityStore::load(dir.path());
    let records = &reloaded.records().records;
    for (idx, id) in ids.iter().enumerate() {
        let rec = records.get(id).expect("record persisted");
        if idx < 20 {
            assert_eq!(rec.state, PaneState::Closed, "pane {id} should be Closed");
        } else if idx == 24 {
            assert_eq!(
                rec.state,
                PaneState::Exited,
                "pane {id} exited during failed close"
            );
            assert_eq!(rec.exit_code, Some(42));
        } else {
            assert_eq!(
                rec.state,
                PaneState::Running,
                "pane {id} should roll back to Running"
            );
        }
    }
}

#[tokio::test]
#[ignore = "10WH benchmark"]
async fn bench_10wh_pane_recorder_batched_closing_many() {
    let panes = 25usize;

    // Batched path.
    let dir_batched = tempfile::tempdir().unwrap();
    let store_batched = Arc::new(PaneContinuityStore::load(dir_batched.path()));
    let rec_batched = Arc::new(PaneRecorder::new(
        store_batched,
        RolePanes::beside(&dir_batched.path().join("pane-continuity.json")),
    ));
    let mut batch_items = Vec::with_capacity(panes);
    for i in 0..panes {
        let id = format!("bench-batch-{i:02}");
        rec_batched.stage(make_pane(&id, "ws-bench"));
        batch_items.push((id, ()));
    }
    rec_batched.flush_blocking().unwrap();
    let t0 = std::time::Instant::now();
    let _ = rec_batched
        .closing_many(batch_items, 8, |_, _| async { Ok::<(), ()>(()) }, |_| false)
        .await
        .unwrap();
    let batched_ms = t0.elapsed().as_secs_f64() * 1000.0;

    // Sequential baseline.
    let dir_seq = tempfile::tempdir().unwrap();
    let store_seq = Arc::new(PaneContinuityStore::load(dir_seq.path()));
    let rec_seq = Arc::new(PaneRecorder::new(
        store_seq,
        RolePanes::beside(&dir_seq.path().join("pane-continuity.json")),
    ));
    let mut seq_ids = Vec::with_capacity(panes);
    for i in 0..panes {
        let id = format!("bench-seq-{i:02}");
        rec_seq.stage(make_pane(&id, "ws-bench"));
        seq_ids.push(id);
    }
    rec_seq.flush_blocking().unwrap();
    let t1 = std::time::Instant::now();
    for id in &seq_ids {
        let _ = rec_seq
            .closing(id, async { Ok::<(), ()>(()) }, |_| false)
            .await
            .unwrap();
    }
    let sequential_ms = t1.elapsed().as_secs_f64() * 1000.0;

    println!(
        "10WH_BENCH pane_recorder_closing_many panes={panes} batched_ms={batched_ms:.2} sequential_ms={sequential_ms:.2} speedup={:.2}x",
        sequential_ms / batched_ms.max(0.001)
    );
}
