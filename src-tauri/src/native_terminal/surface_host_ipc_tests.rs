//! Integration-style unit tests exercising `surface_host` together with `crate::ipc::native_terminal`
//! and `crate::window_registry::WindowRegistry`.

use std::sync::atomic::Ordering;
use std::sync::Arc;

use parking_lot::Mutex;
use tauri::{Listener, Manager, Window};

use crate::daemon::DaemonStreamMessage;
use crate::native_terminal::composition::LogicalBounds;
use crate::native_terminal::surface_adapter::RenderDispatch;
use crate::native_terminal::surface_host::test_support::{
    DirectRenderHarness, FrameEvent, SimulatedAcquisition,
};
use crate::native_terminal::surface_host::{
    NativeTerminalSurfaceHostState, NATIVE_TERMINAL_AGENT_STATE_EVENT,
};
use crate::native_terminal::{NativeTerminalInput, TerminalEngine};

#[tokio::test]
async fn bounds_ipc_resolves_on_the_deferred_gpu_presentation() {
    // The blank-screen regression: a native surface defers EVERY direct render, so a bounds
    // IPC that only re-rendered while `render_deferred` stayed true never resolved, and the
    // frontend never marked the pane presented. The GPU completion is the only presentation
    // evidence, so it must be what ends the wait.
    let mut harness =
        DirectRenderHarness::with_deferred_direct_frames(vec![SimulatedAcquisition::Frame]);
    harness._app.manage(harness.state.clone());
    harness
        .window
        .state::<RenderDispatch>()
        .require_deferred
        .store(false, Ordering::SeqCst);
    let bounds = harness.request.bounds;

    let app_handle = harness._app.handle().clone();
    let mut command = Box::pin(crate::ipc::native_terminal::cmd_native_terminal_set_bounds(
        harness.window.clone(),
        app_handle.state::<NativeTerminalSurfaceHostState>(),
        harness.request.session_id.clone(),
        crate::ipc::native_terminal::NativeTerminalLogicalRect {
            x: bounds.x,
            y: bounds.y,
            width: bounds.width,
            height: bounds.height,
        },
        bounds.scale_factor,
        None,
        None,
    ));
    assert!(
        futures_util::poll!(command.as_mut()).is_pending(),
        "a deferred frame has not reached the screen yet"
    );
    assert!(
        harness.events.lock().is_empty(),
        "the direct path must not paint inline; the GPU pass owns presentation"
    );

    // The deferred GPU pass is the only paint, and its completion is the signal.
    harness.execute_dispatched().await;

    let receipt = tokio::time::timeout(std::time::Duration::from_secs(5), command)
        .await
        .expect("a deferred bounds render must be acknowledged by its GPU presentation")
        .expect("bounds IPC must succeed once the frame is presented");

    assert!(
        receipt.presented,
        "the acknowledged receipt must carry the actual presentation"
    );
    assert!(!receipt.render_deferred);
    assert_eq!(
        *harness.events.lock(),
        vec![FrameEvent::Acquire, FrameEvent::Presented]
    );
}


#[tokio::test]
async fn bounds_ipc_presents_when_browser_child_is_open() {
    // Given: the shell and an embedded browser share the main native window, and the native
    // target defers the direct render to the scheduled GPU pass exactly like production.
    let mut harness =
        DirectRenderHarness::with_deferred_direct_frames(vec![SimulatedAcquisition::Frame]);
    harness._app.manage(harness.state.clone());
    harness
        .window
        .state::<RenderDispatch>()
        .require_deferred
        .store(false, Ordering::SeqCst);
    let _browser = harness
        ._app
        .get_window("main")
        .unwrap()
        .add_child(
            tauri::webview::WebviewBuilder::new(
                "browser-regression",
                tauri::WebviewUrl::default(),
            ),
            tauri::LogicalPosition::new(0.0, 0.0),
            tauri::LogicalSize::new(400.0, 300.0),
        )
        .unwrap();
    assert!(harness._app.get_webview_window("main").is_none());
    let bounds = harness.request.bounds;

    // When: the frontend updates an attached terminal's bounds.
    let app_handle = harness._app.handle().clone();
    let mut command = Box::pin(crate::ipc::native_terminal::cmd_native_terminal_set_bounds(
        harness.window.clone(),
        app_handle.state::<NativeTerminalSurfaceHostState>(),
        harness.request.session_id.clone(),
        crate::ipc::native_terminal::NativeTerminalLogicalRect {
            x: bounds.x,
            y: bounds.y,
            width: bounds.width,
            height: bounds.height,
        },
        bounds.scale_factor,
        None,
        None,
    ));
    assert!(
        futures_util::poll!(command.as_mut()).is_pending(),
        "the direct call only defers; nothing has reached the screen yet"
    );
    assert!(
        harness.events.lock().is_empty(),
        "the direct path must not paint inline; the GPU pass owns presentation"
    );

    // The scheduled GPU pass is the only paint, and its presentation ends the wait.
    harness.execute_dispatched().await;
    let receipt = tokio::time::timeout(std::time::Duration::from_secs(5), command)
        .await
        .expect("browser child must not make the main terminal window unavailable")
        .expect("browser child must not make the main terminal window unavailable");

    // Then: the normal surface host presents the frame and acknowledges it.
    assert!(receipt.presented);
    assert!(!receipt.render_deferred);
    assert_eq!(
        *harness.events.lock(),
        vec![FrameEvent::Acquire, FrameEvent::Presented]
    );
}

/// Adds a managed window registry and a second app window `ws-test` to the harness app.
fn add_secondary_owner_window(
    harness: &DirectRenderHarness,
) -> Window<tauri::test::MockRuntime> {
    harness
        ._app
        .manage(crate::window_registry::WindowRegistry::default());
    let secondary = tauri::WebviewWindowBuilder::new(
        &harness._app,
        "ws-test",
        tauri::WebviewUrl::default(),
    )
    .build()
    .unwrap();
    // Only dispatches after this point belong to the test.
    harness
        .window
        .state::<RenderDispatch>()
        .dispatch_windows
        .lock()
        .clear();
    secondary.as_ref().window()
}

/// Second window joins the harness session as a viewer through the production registration.
fn join_as_viewer(
    harness: &DirectRenderHarness,
    secondary: &Window<tauri::test::MockRuntime>,
    bounds: Option<LogicalBounds>,
    events: Arc<Mutex<Vec<FrameEvent>>>,
) -> Option<crate::daemon::protocol::PaneAttachTuple> {
    harness
        .join_injected_viewer(secondary, bounds, events)
        .expect("a live session is shareable")
}

/// Runs every queued main-thread task (and the tasks they queue) until none is left.
async fn drain_dispatched(harness: &mut DirectRenderHarness) {
    for _ in 0..32 {
        harness.await_submissions().await;
        match harness.dispatched.try_recv() {
            Ok(task) => task(),
            Err(_) => return,
        }
    }
}

fn presented_count(events: &Arc<Mutex<Vec<FrameEvent>>>) -> usize {
    events
        .lock()
        .iter()
        .filter(|event| **event == FrameEvent::Presented)
        .count()
}

fn viewer_test_harness() -> (DirectRenderHarness, Window<tauri::test::MockRuntime>) {
    let harness =
        DirectRenderHarness::new((0..16).map(|_| SimulatedAcquisition::Frame).collect());
    harness
        .window
        .state::<RenderDispatch>()
        .require_deferred
        .store(false, Ordering::SeqCst);
    let secondary = add_secondary_owner_window(&harness);
    crate::window_registry::record_viewer(
        harness._app.handle(),
        &harness.request.session_id,
        "main",
    );
    (harness, secondary)
}

#[tokio::test]
async fn two_viewers_of_one_session_both_receive_frames_without_a_new_attempt() {
    let (mut harness, secondary) = viewer_test_harness();
    let session_id = harness.request.session_id.clone();
    let generation_before = harness.state.session_attempt_generation(&session_id);
    let tuple_before = harness.state.session_attach_tuple(&session_id);
    let viewer_events = Arc::new(Mutex::new(Vec::new()));

    let adopted = join_as_viewer(&harness, &secondary, None, Arc::clone(&viewer_events));

    assert_eq!(
        adopted, tuple_before,
        "the viewer adopts the active tuple verbatim"
    );
    assert_eq!(
        harness.state.session_attempt_generation(&session_id),
        generation_before
    );
    assert_eq!(
        harness.state.session_attach_tuple(&session_id),
        tuple_before
    );
    assert!(
        harness.state.session_is_shareable(&session_id),
        "pump and stream stay live"
    );
    assert_eq!(
        harness.state.viewer_windows(&session_id),
        vec!["main", "ws-test"]
    );
    // `register_viewer_with` schedules an initial paint for `ws-test`; drain it before
    // sending output so `execute_dispatched` below awaits the output frame rather than
    // consuming the initial viewer paint before the stream pump runs.
    drain_dispatched(&mut harness).await;
    harness.events.lock().clear();
    viewer_events.lock().clear();
    harness
        .window
        .state::<RenderDispatch>()
        .dispatch_windows
        .lock()
        .clear();

    harness
        ._output
        .send(DaemonStreamMessage::Output {
            session_id: session_id.clone().into(),
            sequence: 2,
            data: b"shared output\r\n".to_vec().into(),
            metrics_read_unix_micros: None,
        })
        .await
        .unwrap();
    // The output publish schedules exactly one coordinator dispatch; await it.
    harness.execute_dispatched().await;
    drain_dispatched(&mut harness).await;

    assert!(
        presented_count(&harness.events) >= 1,
        "the original window presents"
    );
    assert!(
        presented_count(&viewer_events) >= 1,
        "the viewer window presents too"
    );
    let windows = harness
        .window
        .state::<RenderDispatch>()
        .dispatch_windows
        .lock()
        .clone();
    assert!(windows.iter().any(|label| label == "main"), "{windows:?}");
    assert!(
        windows.iter().any(|label| label == "ws-test"),
        "{windows:?}"
    );
}

#[tokio::test]
async fn viewer_detach_leaves_the_other_window_presenting() {
    let (mut harness, secondary) = viewer_test_harness();
    let session_id = harness.request.session_id.clone();
    join_as_viewer(&harness, &secondary, None, Arc::new(Mutex::new(Vec::new())));
    drain_dispatched(&mut harness).await;
    let tuple = harness.state.session_attach_tuple(&session_id);

    assert!(harness
        .state
        .detach_viewer_fenced(&session_id, tuple.as_ref(), "ws-test"));
    assert_eq!(harness.state.viewer_windows(&session_id), vec!["main"]);
    assert!(
        harness.state.ensure_surface_attached(&session_id).is_ok(),
        "main keeps its surface"
    );
    assert!(harness.state.session_is_shareable(&session_id));

    harness
        ._output
        .send(DaemonStreamMessage::Output {
            session_id: session_id.clone().into(),
            sequence: 2,
            data: b"after viewer detach\r\n".to_vec().into(),
            metrics_read_unix_micros: None,
        })
        .await
        .unwrap();
    harness.execute_dispatched().await;
    assert!(presented_count(&harness.events) >= 1);

    // The last viewer's detach is the ordinary background detach.
    assert!(harness
        .state
        .detach_viewer_fenced(&session_id, tuple.as_ref(), "main"));
    assert!(!harness.state.has_session_host(&session_id));
    assert!(harness.state.ensure_surface_attached(&session_id).is_err());
}

#[tokio::test]
async fn pty_size_follows_the_most_recently_focused_viewer() {
    let (mut harness, secondary) = viewer_test_harness();
    let session_id = harness.request.session_id.clone();
    let original = harness.state.session_layout(&session_id).unwrap();
    let small = LogicalBounds {
        x: 0.0,
        y: 0.0,
        width: 400.0,
        height: 240.0,
        scale_factor: 1.0,
    };
    join_as_viewer(
        &harness,
        &secondary,
        Some(small),
        Arc::new(Mutex::new(Vec::new())),
    );
    drain_dispatched(&mut harness).await;

    // Joining never resizes the shared PTY: main still drives it.
    assert_eq!(
        harness.state.size_driver(&session_id).as_deref(),
        Some("main")
    );
    let after_join = harness.state.session_layout(&session_id).unwrap();
    assert_eq!(
        (after_join.cols, after_join.rows),
        (original.cols, original.rows)
    );

    assert!(harness.state.note_viewer_focused(&session_id, "ws-test"));
    assert_eq!(
        harness.state.size_driver(&session_id).as_deref(),
        Some("ws-test")
    );
    let driven = harness.state.session_layout(&session_id).unwrap();
    assert!(
        driven.cols < original.cols && driven.rows < original.rows,
        "{driven:?} vs {original:?}"
    );
    // Re-focusing the current driver is a no-op, so focus churn cannot ping-pong the PTY.
    assert!(!harness.state.note_viewer_focused(&session_id, "ws-test"));

    assert!(harness.state.note_viewer_focused(&session_id, "main"));
    let back = harness.state.session_layout(&session_id).unwrap();
    assert_eq!((back.cols, back.rows), (original.cols, original.rows));
}

#[tokio::test]
async fn closing_the_size_driving_window_resizes_to_the_survivor_bounds() {
    let (mut harness, secondary) = viewer_test_harness();
    let session_id = harness.request.session_id.clone();
    let original = harness.state.session_layout(&session_id).unwrap();
    let small = LogicalBounds {
        x: 0.0,
        y: 0.0,
        width: 400.0,
        height: 240.0,
        scale_factor: 1.0,
    };
    join_as_viewer(
        &harness,
        &secondary,
        Some(small),
        Arc::new(Mutex::new(Vec::new())),
    );
    drain_dispatched(&mut harness).await;
    assert_eq!(
        harness.state.size_driver(&session_id).as_deref(),
        Some("main")
    );
    let survivor_bounds = harness.viewer_logical_bounds(&session_id, "ws-test")
    .expect("viewer keeps its own bounds");

    harness.state.forget_window_viewers("main");

    // The survivor now drives the PTY with its own geometry, not the closed window's.
    assert_eq!(
        harness.state.size_driver(&session_id).as_deref(),
        Some("ws-test")
    );
    assert_eq!(
        harness.state.session_logical_bounds(&session_id),
        Some(survivor_bounds)
    );
    let resized = harness.state.session_layout(&session_id).unwrap();
    assert!(
        resized.cols < original.cols && resized.rows < original.rows,
        "{resized:?} vs {original:?}"
    );
}

#[tokio::test]
async fn closing_the_original_window_keeps_the_viewer_presenting() {
    let (mut harness, secondary) = viewer_test_harness();
    let session_id = harness.request.session_id.clone();
    let viewer_events = Arc::new(Mutex::new(Vec::new()));
    join_as_viewer(&harness, &secondary, None, Arc::clone(&viewer_events));
    drain_dispatched(&mut harness).await;
    let presented_before = presented_count(&viewer_events);

    assert_eq!(
        harness.state.forget_window_viewers("main"),
        vec![session_id.clone()]
    );
    let registry = harness
        ._app
        .state::<crate::window_registry::WindowRegistry>();
    assert!(
        registry.forget_window("main").is_empty(),
        "a still-presented session is not orphaned"
    );
    assert_eq!(registry.owner(&session_id).as_deref(), Some("ws-test"));
    assert_eq!(harness.state.viewer_windows(&session_id), vec!["ws-test"]);
    assert_eq!(
        harness.state.size_driver(&session_id).as_deref(),
        Some("ws-test")
    );
    assert!(
        harness.state.session_is_shareable(&session_id),
        "session and pump survive"
    );

    harness
        ._output
        .send(DaemonStreamMessage::Output {
            session_id: session_id.clone().into(),
            sequence: 2,
            data: b"after close\r\n".to_vec().into(),
            metrics_read_unix_micros: None,
        })
        .await
        .unwrap();
    // The output publish schedules exactly one coordinator dispatch, now on ws-test; await it.
    harness.execute_dispatched().await;
    drain_dispatched(&mut harness).await;
    assert!(
        presented_count(&viewer_events) > presented_before,
        "the clone keeps presenting"
    );
}

#[tokio::test]
async fn output_for_a_session_owned_by_a_secondary_window_renders_on_that_window() {
    let mut harness = DirectRenderHarness::new(vec![SimulatedAcquisition::Frame]);
    harness
        .window
        .state::<RenderDispatch>()
        .require_deferred
        .store(false, Ordering::SeqCst);
    let _secondary = add_secondary_owner_window(&harness);
    harness
        ._app
        .state::<crate::window_registry::WindowRegistry>()
        .set_owner(&harness.request.session_id, "ws-test");
    // The surface lives in the owning window: renders follow the window presenting it.
    harness.move_viewer_host(&harness.request.session_id, "main", "ws-test");

    harness
        ._output
        .send(DaemonStreamMessage::Output {
            session_id: harness.request.session_id.clone().into(),
            sequence: 2,
            data: b"owned by ws-test\r\n".to_vec().into(),
            metrics_read_unix_micros: None,
        })
        .await
        .unwrap();
    harness.execute_dispatched().await;

    let dispatched = harness
        .window
        .state::<RenderDispatch>()
        .dispatch_windows
        .lock()
        .clone();
    assert!(!dispatched.is_empty(), "output must schedule a render");
    assert!(
        dispatched.iter().all(|label| label == "ws-test"),
        "renders for a ws-test session must run on ws-test, got {dispatched:?}"
    );
}

#[tokio::test]
async fn session_events_for_a_secondary_window_session_reach_only_that_window() {
    use tauri::Listener;
    let harness = DirectRenderHarness::new(vec![]);
    let secondary = add_secondary_owner_window(&harness);
    harness
        ._app
        .state::<crate::window_registry::WindowRegistry>()
        .set_owner(&harness.request.session_id, "ws-test");
    let (main_sender, mut main_received) = tokio::sync::mpsc::unbounded_channel();
    let (ws_sender, mut ws_received) = tokio::sync::mpsc::unbounded_channel();
    let main_listener =
        harness
            .window
            .listen(NATIVE_TERMINAL_AGENT_STATE_EVENT, move |event| {
                let _ = main_sender.send(event.payload().to_string());
            });
    let ws_listener = secondary.listen(NATIVE_TERMINAL_AGENT_STATE_EVENT, move |event| {
        let _ = ws_sender.send(event.payload().to_string());
    });

    let message = serde_json::from_value(serde_json::json!({
        "type": "agentState",
        "sessionId": harness.request.session_id,
        "state": "working",
        "agent": "omo",
        "isSnapshot": false,
    }))
    .unwrap();
    harness._output.send(message).await.unwrap();
    let payload = tokio::time::timeout(std::time::Duration::from_secs(3), ws_received.recv())
        .await
        .expect("the owner window must receive its session's agent state")
        .unwrap();
    let payload: serde_json::Value = serde_json::from_str(&payload).unwrap();
    assert_eq!(payload["sessionId"], harness.request.session_id);
    assert!(
        main_received.try_recv().is_err(),
        "main must not receive a ws-test session's agent state"
    );
    harness.window.unlisten(main_listener);
    secondary.unlisten(ws_listener);
}

#[tokio::test]
async fn input_receipt_for_a_secondary_window_session_dispatches_on_that_window() {
    let mut harness = DirectRenderHarness::new(vec![]);
    let _secondary = add_secondary_owner_window(&harness);
    harness
        ._app
        .state::<crate::window_registry::WindowRegistry>()
        .set_owner(&harness.request.session_id, "ws-test");
    let app_handle = harness._app.handle().clone();
    let state = harness.state.clone();
    let session_id = harness.request.session_id.clone();
    let receipt = tokio::spawn(async move {
        crate::ipc::native_terminal::dispatch_native_terminal_receipt(
            &app_handle,
            &state,
            &session_id,
        )
        .await
    });
    let task =
        tokio::time::timeout(std::time::Duration::from_secs(5), harness.dispatched.recv())
            .await
            .expect("the receipt must be dispatched to a window main thread")
            .expect("dispatch channel open");
    task();
    let receipt = tokio::time::timeout(std::time::Duration::from_secs(5), receipt)
        .await
        .expect("the receipt must resolve once its main-thread task ran")
        .unwrap();
    assert!(
        receipt.is_ok(),
        "receipt for an attached session: {receipt:?}"
    );
    let dispatched = harness
        .window
        .state::<RenderDispatch>()
        .dispatch_windows
        .lock()
        .clone();
    assert_eq!(dispatched, vec!["ws-test".to_string()]);
}

#[tokio::test]
async fn bounds_ipc_from_a_secondary_window_renders_on_that_window() {
    let mut harness =
        DirectRenderHarness::with_deferred_direct_frames(vec![SimulatedAcquisition::Frame]);
    harness._app.manage(harness.state.clone());
    harness
        .window
        .state::<RenderDispatch>()
        .require_deferred
        .store(false, Ordering::SeqCst);
    let secondary = add_secondary_owner_window(&harness);
    let bounds = harness.request.bounds;
    // The tab moved to ws-test: main no longer presents it and ws-test's surface does. Hosts
    // are per window, so the moved surface lives under ws-test's label.
    harness.move_viewer_host(&harness.request.session_id, "main", "ws-test");

    let app_handle = harness._app.handle().clone();
    let command = crate::ipc::native_terminal::cmd_native_terminal_set_bounds(
        secondary.clone(),
        app_handle.state::<NativeTerminalSurfaceHostState>(),
        harness.request.session_id.clone(),
        crate::ipc::native_terminal::NativeTerminalLogicalRect {
            x: bounds.x,
            y: bounds.y,
            width: bounds.width,
            height: bounds.height,
        },
        bounds.scale_factor,
        None,
        None,
    );
    let mut command = Box::pin(command);
    assert!(futures_util::poll!(command.as_mut()).is_pending());
    harness.execute_dispatched().await;
    let receipt = tokio::time::timeout(std::time::Duration::from_secs(5), command)
        .await
        .expect("bounds IPC from ws-test must resolve on its presentation")
        .expect("bounds IPC from ws-test must succeed");
    assert!(receipt.presented);

    let dispatched = harness
        .window
        .state::<RenderDispatch>()
        .dispatch_windows
        .lock()
        .clone();
    assert!(
        !dispatched.is_empty(),
        "the deferred frame must be dispatched"
    );
    assert!(
        dispatched.iter().all(|label| label == "ws-test"),
        "bounds IPC from ws-test must render on ws-test, got {dispatched:?}"
    );
}


#[tokio::test]
async fn synchronized_output_bounds_ipc_waits_for_actual_presentation() {
    // The native target defers every direct render, so the acknowledgement can only come from
    // the GPU pass that paints the frame the transaction releases.
    let mut harness = DirectRenderHarness::with_deferred_direct_frames(vec![
        SimulatedAcquisition::Frame,
        SimulatedAcquisition::Frame,
    ]);
    harness._app.manage(harness.state.clone());
    harness
        .window
        .state::<RenderDispatch>()
        .require_deferred
        .store(false, Ordering::SeqCst);
    // Settle the surface's first frame before the transaction opens, so the only paint left to
    // observe is the replacement frame the transaction releases.
    harness
        .state
        .render(&harness.window, harness.request.clone())
        .unwrap();
    harness.execute_dispatched().await;
    harness.events.lock().clear();
    harness
        .state
        .with_session_terminal(&harness.request.session_id, |terminal| {
            terminal.feed_str("\x1b[?2026hpartial")
        })
        .unwrap();
    let bounds = harness.request.bounds;
    let app_handle = harness._app.handle().clone();
    let mut command = Box::pin(crate::ipc::native_terminal::cmd_native_terminal_set_bounds(
        harness.window.clone(),
        app_handle.state::<NativeTerminalSurfaceHostState>(),
        harness.request.session_id.clone(),
        crate::ipc::native_terminal::NativeTerminalLogicalRect {
            x: bounds.x,
            y: bounds.y,
            width: bounds.width,
            height: bounds.height,
        },
        bounds.scale_factor,
        None,
        None,
    ));

    assert!(
        futures_util::poll!(command.as_mut()).is_pending(),
        "bounds IPC must not acknowledge an unpresented replacement surface"
    );
    assert!(harness.events.lock().is_empty());

    harness
        ._output
        .send(DaemonStreamMessage::Output {
            session_id: harness.request.session_id.clone().into(),
            sequence: 2,
            data: b"\rcomplete\x1b[?2026l".to_vec().into(),
            metrics_read_unix_micros: None,
        })
        .await
        .unwrap();
    // The transaction has ended: the pump's frame is presented by its GPU pass, and that
    // presentation is the only signal the bounds IPC accepts.
    harness.execute_dispatched().await;
    let receipt = tokio::time::timeout(std::time::Duration::from_secs(5), command)
        .await
        .unwrap()
        .unwrap();
    assert!(receipt.presented);
    assert!(!receipt.render_deferred);
    assert_eq!(
        *harness.events.lock(),
        vec![FrameEvent::Acquire, FrameEvent::Presented]
    );
}

#[tokio::test]
async fn deferred_bounds_retry_does_not_restore_obsolete_width() {
    for newest_finishes_first in [false, true] {
        let mut harness = DirectRenderHarness::with_deferred_direct_frames(vec![
            SimulatedAcquisition::Frame,
            SimulatedAcquisition::Frame,
            SimulatedAcquisition::Frame,
        ]);
        harness._app.manage(harness.state.clone());
        harness
            .window
            .state::<RenderDispatch>()
            .require_deferred
            .store(false, Ordering::SeqCst);
        // Settle the surface's first frame before the transaction opens, so the only paint
        // left to observe is the replacement frame the transaction releases.
        harness
            .state
            .render(&harness.window, harness.request.clone())
            .unwrap();
        harness.execute_dispatched().await;
        let resizes = Arc::new(Mutex::new(Vec::new()));
        let recorded = Arc::clone(&resizes);
        assert!(harness
            .state
            .set_pty_resize_sink_if_absent(Arc::new(move |_, cols, rows| {
                recorded.lock().push((cols, rows));
            })));
        harness
            .state
            .with_session_terminal(&harness.request.session_id, |terminal| {
                terminal.feed_str("\x1b[?2026hpartial")
            })
            .unwrap();
        let app_handle = harness._app.handle().clone();
        let mut old_command =
            Box::pin(crate::ipc::native_terminal::cmd_native_terminal_set_bounds(
                harness.window.clone(),
                app_handle.state::<NativeTerminalSurfaceHostState>(),
                harness.request.session_id.clone(),
                crate::ipc::native_terminal::NativeTerminalLogicalRect {
                    x: 0.0,
                    y: 0.0,
                    width: 640.0,
                    height: 480.0,
                },
                1.0,
                None,
                None,
            ));
        assert!(futures_util::poll!(old_command.as_mut()).is_pending());
        let mut latest_command =
            Box::pin(crate::ipc::native_terminal::cmd_native_terminal_set_bounds(
                harness.window.clone(),
                app_handle.state::<NativeTerminalSurfaceHostState>(),
                harness.request.session_id.clone(),
                crate::ipc::native_terminal::NativeTerminalLogicalRect {
                    x: 0.0,
                    y: 0.0,
                    width: 900.0,
                    height: 480.0,
                },
                1.0,
                None,
                None,
            ));
        assert!(futures_util::poll!(latest_command.as_mut()).is_pending());

        let mut updates = harness
            .state
            .subscribe_session_update(&harness.request.session_id)
            .unwrap();
        harness
            ._output
            .send(DaemonStreamMessage::Output {
                session_id: harness.request.session_id.clone().into(),
                sequence: 2,
                data: b"\rcomplete\x1b[?2026l".to_vec().into(),
                metrics_read_unix_micros: None,
            })
            .await
            .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(5), updates.changed())
            .await
            .unwrap()
            .unwrap();
        // The transaction has ended: the pump's frame is presented by its GPU pass, and that
        // presentation resolves both outstanding bounds requests.
        harness.execute_dispatched().await;
        let (old_receipt, latest) =
            tokio::time::timeout(std::time::Duration::from_secs(5), async {
                if newest_finishes_first {
                    let latest = latest_command.await.unwrap();
                    (old_command.await.unwrap(), latest)
                } else {
                    let old_receipt = old_command.await.unwrap();
                    assert_eq!(
                        harness
                            .state
                            .session_logical_bounds(&harness.request.session_id)
                            .unwrap()
                            .width,
                        900.0
                    );
                    (old_receipt, latest_command.await.unwrap())
                }
            })
            .await
            .unwrap();

        assert!(latest.presented);
        assert!(old_receipt.presented);
        assert_eq!(
            harness
                .state
                .session_logical_bounds(&harness.request.session_id)
                .unwrap()
                .width,
            900.0
        );
        assert_eq!(
            harness
                .viewer_logical_bounds(&harness.request.session_id, "main")
                .unwrap()
                .width,
            900.0
        );
        assert_eq!(
            harness
                .state
                .with_session_terminal(&harness.request.session_id, |terminal| {
                    terminal.dimensions()
                })
                .unwrap(),
            (latest.cols, latest.rows)
        );
        assert_eq!(
            resizes.lock().last().copied(),
            Some((latest.cols, latest.rows))
        );
    }
}

#[tokio::test]
async fn synchronized_output_bounds_ipc_finishes_on_detach_or_stream_end() {
    for detach in [false, true] {
        let mut harness =
            DirectRenderHarness::with_deferred_direct_frames(vec![SimulatedAcquisition::Frame]);
        harness._app.manage(harness.state.clone());
        harness
            .window
            .state::<RenderDispatch>()
            .require_deferred
            .store(false, Ordering::SeqCst);
        harness
            .state
            .with_session_terminal(&harness.request.session_id, |terminal| {
                terminal.feed_str("\x1b[?2026hpartial")
            })
            .unwrap();
        let bounds = harness.request.bounds;
        let app_handle = harness._app.handle().clone();
        let mut command =
            Box::pin(crate::ipc::native_terminal::cmd_native_terminal_set_bounds(
                harness.window.clone(),
                app_handle.state::<NativeTerminalSurfaceHostState>(),
                harness.request.session_id.clone(),
                crate::ipc::native_terminal::NativeTerminalLogicalRect {
                    x: bounds.x,
                    y: bounds.y,
                    width: bounds.width,
                    height: bounds.height,
                },
                bounds.scale_factor,
                None,
                None,
            ));
        assert!(futures_util::poll!(command.as_mut()).is_pending());

        if detach {
            harness.state.detach_session(&harness.request.session_id);
        } else {
            let (replacement, _) = tokio::sync::mpsc::channel(1);
            drop(std::mem::replace(&mut harness._output, replacement));
            // The stream ends with the transaction still open: the pump's own frame is the
            // paint that finishes the request, so run its GPU pass before awaiting it.
            harness.execute_dispatched().await;
        }
        let result = tokio::time::timeout(std::time::Duration::from_secs(5), command)
            .await
            .expect("termination must wake the outstanding bounds request");

        if detach {
            assert!(result.is_err());
            assert_eq!(*harness.events.lock(), vec![FrameEvent::Destroyed]);
        } else {
            assert!(result.unwrap().presented);
            assert_eq!(
                *harness.events.lock(),
                vec![FrameEvent::Acquire, FrameEvent::Presented]
            );
        }
    }
}

#[tokio::test]
async fn unpresented_bounds_ipc_returns_after_wait_bound_with_geometry_applied() {
    let harness = DirectRenderHarness::new(vec![SimulatedAcquisition::Frame]);
    harness._app.manage(harness.state.clone());
    harness
        .window
        .state::<RenderDispatch>()
        .require_deferred
        .store(false, Ordering::SeqCst);
    // An open synchronized-output transaction drops every frame without a presentation and,
    // with no further output, nothing else would ever wake the request.
    harness
        .state
        .with_session_terminal(&harness.request.session_id, |terminal| {
            terminal.feed_str("\x1b[?2026hpartial")
        })
        .unwrap();
    let narrowed_width = harness.request.bounds.width / 2.0;
    let command = crate::ipc::native_terminal::cmd_native_terminal_set_bounds(
        harness.window.clone(),
        harness._app.state::<NativeTerminalSurfaceHostState>(),
        harness.request.session_id.clone(),
        crate::ipc::native_terminal::NativeTerminalLogicalRect {
            x: harness.request.bounds.x,
            y: harness.request.bounds.y,
            width: narrowed_width,
            height: harness.request.bounds.height,
        },
        harness.request.bounds.scale_factor,
        None,
        None,
    );

    let receipt = tokio::time::timeout(std::time::Duration::from_secs(5), command)
        .await
        .expect("an unpresentable frame must not hold the bounds request open")
        .unwrap();

    assert!(!receipt.presented);
    assert!(receipt.render_deferred);
    assert_eq!(
        harness
            .state
            .session_logical_bounds(&harness.request.session_id)
            .unwrap()
            .width,
        narrowed_width
    );
    assert_eq!(
        harness
            .state
            .with_session_terminal(&harness.request.session_id, |terminal| {
                terminal.dimensions()
            })
            .unwrap(),
        (receipt.cols, receipt.rows)
    );
}


#[tokio::test]
async fn send_input_does_not_wait_for_a_blocked_main_thread() {
    let harness = DirectRenderHarness::new(vec![]);
    // Blocked main thread: queue the dispatch (never drained by this test) without
    // requiring an off-thread origin, so the receipt rendezvous can never complete.
    harness
        .window
        .state::<RenderDispatch>()
        .require_deferred
        .store(false, Ordering::SeqCst);
    let session_id = &harness.request.session_id;
    let input = NativeTerminalInput::Text {
        text: "x".to_string(),
    };
    let start = std::time::Instant::now();
    let result = crate::ipc::native_terminal::send_native_terminal_input_with_writer(
        harness._app.handle(),
        &harness.state,
        session_id,
        &input,
        |_bytes| async { Ok(()) },
    )
    .await;
    let elapsed = start.elapsed();

    // The keystroke is complete once the write lands. The receipt only positions the IME
    // candidate window and is delivered out of band, so a busy main thread must not hold
    // the keystroke: that wait is what queued typing behind the rendezvous.
    result.expect("a written keystroke must succeed while the main thread is blocked");
    assert!(
        elapsed < crate::ipc::native_terminal::NATIVE_TERMINAL_RECEIPT_TIMEOUT,
        "send_input waited for the blocked main thread: {elapsed:?}"
    );
}

