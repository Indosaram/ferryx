use serde_json::json;

use super::*;

fn record(request_id: &str, thread_id: &str, prompt: &str) -> Record {
    let input: SendTurnInput = serde_json::from_value(json!({
        "prompt": prompt,
        "requestId": request_id,
        "systemContext": "kept for the resend",
    }))
    .expect("send input");
    Record {
        entry: OutboxEntry {
            request_id: request_id.to_owned(),
            thread_id: thread_id.to_owned(),
            prompt: prompt.to_owned(),
            harness_id: None,
            model_override: None,
            permission_override: None,
            origin_machine_id: "mach-b".to_owned(),
            created_at: "2026-12-16T00:00:00Z".to_owned(),
            state: OutboxState::Queued,
            last_error: None,
        },
        input,
    }
}

fn outbox_in(dir: &tempfile::TempDir) -> Outbox {
    Outbox::at(path_in(dir.path()))
}

#[test]
fn the_outbox_lives_in_the_data_dir_outside_the_hub_dir() {
    let data = Path::new("/data/ferryx");
    let path = path_in(data);
    assert_eq!(path, data.join("supervisor-chat").join("chat-outbox.json"));
    assert!(!path.starts_with(data.join("hub")), "{path:?}");
    assert!(
        daemon_path_for(&ferryx_hub::supervisor_home::SupervisorId::default())
            .is_none_or(|path| path.ends_with(Path::new(DIR_NAME).join(FILE_NAME)))
    );
}

#[tokio::test]
async fn a_queued_send_keeps_its_whole_input_for_the_resend() {
    let dir = tempfile::tempdir().expect("tempdir");
    let outbox = outbox_in(&dir);
    assert_eq!(
        outbox
            .enqueue(record("req-1", "thr-1", "hi"))
            .await
            .expect("queued"),
        Enqueued::Added(Counts {
            queued: 1,
            failed: 0
        })
    );
    assert_eq!(
        outbox
            .enqueue(record("req-1", "thr-1", "hi"))
            .await
            .expect("kept"),
        Enqueued::AlreadyQueued
    );
    let head = outbox.head().await.expect("read").expect("an entry");
    let ChatOp::SendTurn { thread_id, input } = head.op() else {
        panic!("a queued entry is a sendTurn");
    };
    assert_eq!(thread_id, "thr-1");
    assert_eq!(input.request_id.as_deref(), Some("req-1"));
    assert_eq!(input.system_context.as_deref(), Some("kept for the resend"));
}

#[tokio::test]
async fn the_outbox_refuses_past_its_entry_bound_and_keeps_what_it_had() {
    let dir = tempfile::tempdir().expect("tempdir");
    let outbox = outbox_in(&dir);
    for index in 0..MAX_ENTRIES {
        outbox
            .enqueue(record(&format!("req-{index}"), "thr-1", "hi"))
            .await
            .expect("within the bound");
    }
    let full = outbox
        .enqueue(record("req-over", "thr-1", "hi"))
        .await
        .expect_err("over the bound");
    assert_eq!(full.code, ops::CHAT_OUTBOX_FULL);
    assert_eq!(full.status, 409);
    let entries = outbox.entries().await.expect("entries");
    assert_eq!(entries.len(), MAX_ENTRIES);
    assert!(entries.iter().all(|entry| entry.request_id != "req-over"));
}

#[tokio::test]
async fn the_outbox_refuses_past_its_byte_bound() {
    let dir = tempfile::tempdir().expect("tempdir");
    let outbox = outbox_in(&dir);
    outbox
        .enqueue(record("req-small", "thr-1", "hi"))
        .await
        .expect("small");
    let huge = "x".repeat(MAX_BYTES / 2 + 1);
    let full = outbox
        .enqueue(record("req-huge", "thr-1", &huge))
        .await
        .expect_err("over the byte bound");
    assert_eq!(full.code, ops::CHAT_OUTBOX_FULL);
    let entries = outbox.entries().await.expect("entries");
    assert_eq!(entries.len(), 1);
    assert!(std::fs::metadata(outbox.path()).expect("file").len() < MAX_BYTES as u64);
}

#[tokio::test]
async fn the_outbox_file_is_untouched_by_a_hub_dir_swap() {
    let data = tempfile::tempdir().expect("tempdir");
    let hub = data.path().join("hub");
    std::fs::create_dir_all(&hub).expect("hub dir");
    std::fs::write(hub.join("hub.sqlite"), b"old holder state").expect("hub db");
    let outbox = outbox_in(&data);
    outbox
        .enqueue(record("req-1", "thr-1", "survive the takeover"))
        .await
        .expect("queued");
    let before = std::fs::read(outbox.path()).expect("outbox bytes");

    // A checkpoint import replaces the whole hub dir with the staged one.
    let staged = data.path().join("hub.staged");
    std::fs::create_dir_all(&staged).expect("staged dir");
    std::fs::write(staged.join("hub.sqlite"), b"imported checkpoint").expect("staged db");
    std::fs::rename(&hub, data.path().join("hub.old")).expect("retire");
    std::fs::rename(&staged, &hub).expect("promote");
    std::fs::remove_dir_all(data.path().join("hub.old")).expect("drop old");

    assert_eq!(std::fs::read(outbox.path()).expect("outbox bytes"), before);
    let entries = outbox_in(&data).entries().await.expect("entries");
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].prompt, "survive the takeover");
}

#[tokio::test]
async fn settle_and_discard_change_only_the_named_entry() {
    let dir = tempfile::tempdir().expect("tempdir");
    let outbox = outbox_in(&dir);
    outbox
        .enqueue(record("req-1", "thr-1", "a"))
        .await
        .expect("queued");
    outbox
        .enqueue(record("req-2", "thr-2", "b"))
        .await
        .expect("queued");

    let failed = Some((
        OutboxState::Failed,
        Some("thread not found: thr-1".to_owned()),
    ));
    assert_eq!(
        outbox
            .settle("req-1", failed.clone())
            .await
            .expect("settled"),
        Some(Counts {
            queued: 1,
            failed: 1
        })
    );
    assert_eq!(
        outbox.settle("req-1", failed).await.expect("unchanged"),
        None,
        "an unchanged entry is not written again"
    );
    assert_eq!(
        outbox
            .head()
            .await
            .expect("read")
            .map(|record| record.entry.request_id),
        Some("req-2".to_owned()),
        "a failed entry is never delivered"
    );
    assert_eq!(outbox.discard("nope").await.expect("discard"), None);
    assert_eq!(
        outbox.discard("req-1").await.expect("discard"),
        Some(Counts {
            queued: 1,
            failed: 0
        })
    );
    assert_eq!(
        outbox.settle("req-2", None).await.expect("removed"),
        Some(Counts::default())
    );
    assert!(outbox.entries().await.expect("entries").is_empty());
}

#[cfg(unix)]
#[tokio::test]
async fn the_outbox_file_is_owner_only() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().expect("tempdir");
    let outbox = outbox_in(&dir);
    outbox
        .enqueue(record("req-1", "thr-1", "private"))
        .await
        .expect("queued");
    let mode = std::fs::metadata(outbox.path())
        .expect("file")
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o600);
}

#[tokio::test]
async fn a_corrupt_outbox_is_reported_not_emptied() {
    let dir = tempfile::tempdir().expect("tempdir");
    let outbox = outbox_in(&dir);
    std::fs::create_dir_all(outbox.path().parent().expect("parent")).expect("dir");
    std::fs::write(outbox.path(), b"{not json").expect("corrupt");
    let failure = outbox.entries().await.expect_err("unreadable");
    assert_eq!(failure.code, "STORAGE");
    assert_eq!(std::fs::read(outbox.path()).expect("kept"), b"{not json");
}

#[test]
fn outbox_paths_are_isolated_per_bot_and_unreachable_is_not_transient() {
    let dir = tempfile::tempdir().expect("tempdir");
    let default_bot = ferryx_hub::supervisor_home::SupervisorId::default();
    let work_bot = ferryx_hub::supervisor_home::SupervisorId::parse("work").unwrap();
    assert_eq!(
        path_in_for(dir.path(), &default_bot),
        dir.path().join("supervisor-chat").join("chat-outbox.json")
    );
    assert_eq!(
        path_in_for(dir.path(), &work_bot),
        dir.path()
            .join("supervisor-chat")
            .join("chat-outbox-work.json")
    );
    assert!(!transient(&RequestFailure::new(
        ferryx_hub::holder::SUPERVISOR_HOLDER_UNREACHABLE,
        "unreachable"
    )));
    // A holder that switched bots keeps the send queued for the bot's new holder.
    assert!(transient(&RequestFailure::new(
        ferryx_hub::holder::SUPERVISOR_NOT_HOSTED,
        "not hosted"
    )));
}

#[tokio::test]
async fn enqueue_writes_exact_pretty_json_and_leaves_no_temp_file_on_byte_limit() {
    let dir = tempfile::tempdir().expect("tempdir");
    let outbox = outbox_in(&dir);
    outbox
        .enqueue(record("req-exact", "thr-1", "exact payload"))
        .await
        .expect("enqueued");

    let on_disk = std::fs::read(outbox.path()).expect("read outbox");
    let parsed: OutboxFile = serde_json::from_slice(&on_disk).expect("valid json");
    assert_eq!(parsed.version, FILE_VERSION);
    assert_eq!(parsed.records.len(), 1);
    let expected = serde_json::to_vec_pretty(&parsed).expect("serialize");
    assert_eq!(on_disk, expected);

    // Oversized record must fail cleanly without altering disk or leaving a staging temp file.
    let huge = "z".repeat(MAX_BYTES + 1);
    let err = outbox
        .enqueue(record("req-too-big", "thr-1", &huge))
        .await
        .expect_err("must reject");
    assert_eq!(err.code, ops::CHAT_OUTBOX_FULL);
    assert_eq!(std::fs::read(outbox.path()).expect("unchanged"), on_disk);
    let temp = outbox
        .path()
        .with_extension(format!("tmp.{}", std::process::id()));
    assert!(!temp.exists(), "temp file must not remain after rejection");
}

#[tokio::test]
#[ignore = "10WH benchmark"]
async fn bench_chat_outbox_enqueue_single_serialize() {
    let dir = tempfile::tempdir().expect("tempdir");
    let outbox = outbox_in(&dir);
    let payload = "p".repeat(1024);
    let count = 50usize;
    let start = std::time::Instant::now();
    for i in 0..count {
        outbox
            .enqueue(record(&format!("bench-{i}"), "thr-bench", &payload))
            .await
            .expect("enqueue");
    }
    let elapsed_us = start.elapsed().as_micros();
    println!(
        "10WH_BENCH ferryx_hub_runtime.chat_outbox_enqueue count={count} elapsed_us={elapsed_us}"
    );
}
