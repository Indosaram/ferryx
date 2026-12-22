// A read stalled between its screen and its stamp, raced by a newer read of the same pane.

use std::sync::atomic::Ordering;

/// Its first `list_sessions` after a screen read parks until released.
struct GatedPane {
    screen: parking_lot::Mutex<(u64, Vec<u8>)>,
    gate_next_list: std::sync::atomic::AtomicBool,
    /// An incomplete history detects the agent but holds no answerable prompt, so the only
    /// `list_sessions` after the screen read is the transcript read's.
    history_incomplete: bool,
    attached: std::sync::atomic::AtomicBool,
    entered: tokio::sync::Semaphore,
    release: tokio::sync::Semaphore,
}

impl crate::remote::backend::RemoteSessionBackend for GatedPane {
    fn acknowledge_agent_outcome<'a>(
        &'a self,
        _session_id: &'a str,
    ) -> futures_util::future::BoxFuture<'a, Result<(), crate::remote::backend::OutcomeAckError>>
    {
        Box::pin(async { Ok(()) })
    }

    fn list_sessions(&self) -> futures_util::future::BoxFuture<'_, Vec<String>> {
        Box::pin(async move {
            if self.attached.load(Ordering::SeqCst)
                && self.gate_next_list.swap(false, Ordering::SeqCst)
            {
                self.entered.add_permits(1);
                self.release.acquire().await.expect("release").forget();
            }
            vec!["target".to_string()]
        })
    }

    fn describe_session<'a>(
        &'a self,
        session_id: &'a str,
    ) -> futures_util::future::BoxFuture<'a, Result<RemoteSessionDetails, String>> {
        let id = session_id.to_string();
        Box::pin(async move {
            Ok(RemoteSessionDetails {
                session_id: id,
                workspace_id: None,
                worktree_label: None,
                worktree_path: None,
                running: true,
                cols: 100,
                rows: 30,
                hub_owned: false,
            })
        })
    }

    fn attach_with_sequence<'a>(
        &'a self,
        _session_id: &'a str,
        _after_sequence: Option<u64>,
    ) -> futures_util::future::BoxFuture<'a, Result<crate::terminal::SessionAttachment, String>>
    {
        let (sequence, screen) = self.screen.lock().clone();
        let history_incomplete = self.history_incomplete;
        self.attached.store(true, Ordering::SeqCst);
        Box::pin(async move {
            let (sender, receiver) = tokio::sync::broadcast::channel(1);
            std::mem::forget(sender);
            Ok(crate::terminal::SessionAttachment {
                snapshot: crate::terminal::AttachmentSnapshot {
                    session_id: "target".to_string(),
                    history_start_sequence: Some(1),
                    history_end_sequence: Some(sequence),
                    history: screen.clone(),
                    history_segments: vec![crate::terminal::HistorySegment {
                        cols: Some(100),
                        rows: Some(30),
                        bytes: screen,
                    }],
                    gap: None,
                    history_incomplete,
                },
                receiver,
            })
        })
    }

    fn write_input<'a>(
        &'a self,
        _session_id: &'a str,
        _data: &'a [u8],
    ) -> futures_util::future::BoxFuture<'a, Result<(), String>> {
        Box::pin(async { Ok(()) })
    }

    fn resize<'a>(
        &'a self,
        _session_id: &'a str,
        _cols: u16,
        _rows: u16,
    ) -> futures_util::future::BoxFuture<'a, Result<(), String>> {
        Box::pin(async { Ok(()) })
    }

    fn signal<'a>(
        &'a self,
        _session_id: &'a str,
        _signal: crate::terminal::TerminalSignal,
    ) -> futures_util::future::BoxFuture<'a, Result<(), String>> {
        Box::pin(async { Ok(()) })
    }
}

#[tokio::test]
async fn a_stalled_older_read_never_takes_a_newer_stamp() {
    let pane = Arc::new(GatedPane {
        screen: parking_lot::Mutex::new((
            1,
            b"\x1b]0;OmO - orca-lite\x07> refactor\r\n\r\n  Thinking...\r\n  esc to interrupt"
                .to_vec(),
        )),
        gate_next_list: std::sync::atomic::AtomicBool::new(true),
        history_incomplete: false,
        attached: std::sync::atomic::AtomicBool::new(false),
        entered: tokio::sync::Semaphore::new(0),
        release: tokio::sync::Semaphore::new(0),
    });
    let state = Arc::new(RemoteGatewayState::new_with_backend(
        pane.clone(),
        crate::worktree::WorkspaceRegistry::new(),
    ));
    let read = |state: Arc<RemoteGatewayState>| {
        tokio::spawn(async move {
            let op = AgentControlOp::Read {
                session_id: "target".to_string(),
            };
            handle(&state, op).await.expect("read")["session"].clone()
        })
    };
    let wait = std::time::Duration::from_secs(20);
    let older = read(Arc::clone(&state));
    tokio::time::timeout(wait, pane.entered.acquire())
        .await
        .expect("the older read is past its screen read")
        .expect("open")
        .forget();
    *pane.screen.lock() = (
        2,
        b"\x1b[2J\x1b[H\x1b]0;OmO - orca-lite\x07  Run this command?\r\n  rm -rf build/\r\n\r\n  Do you want to proceed?\r\n  1. Yes  2. No".to_vec(),
    );
    let lock = state.agent_events.observation_lock("target");
    let newer = read(Arc::clone(&state));
    // Either the newer read finishes past the stalled one (the defect), or it queues on the
    // session's lock: the map, this test, the older guard and the newer waiter hold it.
    tokio::time::timeout(wait, async {
        while !newer.is_finished() && Arc::strong_count(&lock) < 4 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the newer read finished or queued");
    pane.release.add_permits(1);
    let older = older.await.expect("join older");
    let newer = newer.await.expect("join newer");
    assert!(pane.attached.load(Ordering::SeqCst));
    assert_ne!(
        older["state"], newer["state"],
        "the two reads saw different screens"
    );
    assert!(
        older["observedAt"].as_i64() < newer["observedAt"].as_i64(),
        "older {older} newer {newer}"
    );
}

#[tokio::test]
async fn a_parked_transcript_read_does_not_block_another_observe_of_the_session() {
    let pane = Arc::new(GatedPane {
        screen: parking_lot::Mutex::new((
            1,
            b"\x1b]0;OmO - orca-lite\x07> refactor\r\n\r\n  Thinking...\r\n  esc to interrupt"
                .to_vec(),
        )),
        gate_next_list: std::sync::atomic::AtomicBool::new(true),
        history_incomplete: true,
        attached: std::sync::atomic::AtomicBool::new(false),
        entered: tokio::sync::Semaphore::new(0),
        release: tokio::sync::Semaphore::new(0),
    });
    let state = Arc::new(RemoteGatewayState::new_with_backend(
        pane.clone(),
        crate::worktree::WorkspaceRegistry::new(),
    ));
    let home = tempfile::tempdir().expect("home");
    *state.agent_history_home.write() = Some(home.path().to_path_buf());
    let wait = std::time::Duration::from_secs(20);
    let parked = {
        let state = Arc::clone(&state);
        tokio::spawn(async move { observe_with_line(&state, "target").await.map(|o| o.entry) })
    };
    tokio::time::timeout(wait, pane.entered.acquire())
        .await
        .expect("the read is parked in its transcript read")
        .expect("open")
        .forget();
    // Both the mutation paths' observe and a second list read go past it.
    let mutation = tokio::time::timeout(wait, observe(&state, "target"))
        .await
        .expect("observe is not blocked")
        .expect("observe");
    let listed = tokio::time::timeout(wait, observe_with_line(&state, "target"))
        .await
        .expect("a second read is not blocked")
        .expect("observe");
    assert!(!parked.is_finished(), "the first read is still parked");
    pane.release.add_permits(1);
    let parked = parked.await.expect("join").expect("observe");
    assert!(parked["observedAt"].as_i64() < mutation.entry["observedAt"].as_i64());
    assert!(parked["observedAt"].as_i64() < listed.entry["observedAt"].as_i64());
}

#[test]
fn a_slow_older_line_read_never_replaces_a_newer_line() {
    let bus = crate::agent_control::events::AgentEventBus::new(8);
    let older = bus.begin_line_read();
    let newer = bus.begin_line_read();
    bus.finish_line_read("s", newer, Some("new".to_string()));
    bus.finish_line_read("s", older, Some("old".to_string()));
    assert_eq!(bus.last_line("s").as_deref(), Some("new"));
    bus.remove_session("s");
    assert_eq!(bus.last_line("s"), None);
}
