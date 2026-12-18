//! Frames, the network log, drags and viewport emulation against a stand-in engine
//! ([`FakeCdp`]) that answers CDP calls and forwards CDP events the way the real engine does.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Instant;

use serde_json::{json, Value};

use super::super::fake_cdp::{evaluated, op_of, paint_probe, world, FakeCdp, Reply};
use super::super::service::{with_state_for_test, ADMITTED_CONTROLLER};
use super::super::{ApprovalResolution, ControllerId};
use super::*;

const MAIN_ORIGIN: &str = "https://a.test";
const FRAME_ORIGIN: &str = "https://b.test";

/// The attach event a flattened OOPIF session announces.
fn attached(session: &str, frame: &str, url: &str) -> (Option<String>, String, Value) {
    (
        None,
        "Target.attachedToTarget".into(),
        json!({ "sessionId": session, "targetInfo": { "type": "iframe", "targetId": frame, "url": url } }),
    )
}

/// A page whose main frame (`F1`, a.test) holds a same-origin child (`F3`) and an
/// out-of-process iframe of b.test (`F2`, session `S1`) with one button.
fn framed_page(session: Option<&str>, method: &str, params: &Value) -> Reply {
    match (session, method) {
        (None, "Target.setAutoAttach") => Reply::Events(
            vec![attached("S1", "F2", "https://b.test/embed")],
            Box::new(Reply::Ok(json!({}))),
        ),
        (Some("S1"), "Target.setAutoAttach") => Reply::Ok(json!({})),
        (None, "Page.getFrameTree") => Reply::Ok(json!({ "frameTree": {
            "frame": { "id": "F1", "url": "https://a.test/", "securityOrigin": MAIN_ORIGIN },
            "childFrames": [
                { "frame": { "id": "F3", "parentId": "F1", "url": "https://a.test/same", "securityOrigin": MAIN_ORIGIN } }
            ]
        }})),
        (Some("S1"), "Page.getFrameTree") => Reply::Ok(json!({ "frameTree": {
            "frame": { "id": "F2", "parentId": "F1", "url": "https://b.test/embed", "securityOrigin": FRAME_ORIGIN }
        }})),
        (Some("S1"), "Page.createIsolatedWorld") => {
            assert_eq!(params["frameId"], "F2");
            Reply::Ok(json!({ "executionContextId": 77 }))
        }
        (Some("S1"), "Runtime.evaluate") => {
            assert_eq!(
                params["contextId"], 77,
                "a frame's scripts run in its own isolated world"
            );
            match op_of(params) {
                "observe" => evaluated(json!({
                    "ok": true, "url": "https://b.test/embed", "title": "Embed", "doc": "d",
                    "elements": [{ "reference": "d.1", "role": "button", "name": "Pay", "tagName": "button" }],
                    "frames": []
                })),
                "point" => evaluated(json!({ "ok": true, "point": { "x": 5.0, "y": 6.0 } })),
                _ => evaluated(json!({ "ok": true })),
            }
        }
        (None, "DOM.getFrameOwner") => {
            assert_eq!(params["frameId"], "F2");
            Reply::Ok(json!({ "backendNodeId": 9 }))
        }
        (None, "DOM.getBoxModel") => {
            assert_eq!(params["backendNodeId"], 9);
            Reply::Ok(
                json!({ "model": { "content": [100.0, 200.0, 400.0, 200.0, 400.0, 500.0, 100.0, 500.0] } }),
            )
        }
        _ => Reply::Ok(json!({})),
    }
}

/// A paired controller holding `scopes` on each of `origins`.
fn controller_with_grants(origins: &[&str], scopes: &[GrantScope]) -> ControllerId {
    const SECRET: &str = "0123456789abcdef0123456789abcdef0123456789abcdef";
    with_state_for_test(|state| {
        let now = Instant::now();
        let id = ControllerId::generate();
        let pairing = state
            .request_pairing(id, "frames-test", SECRET, now)
            .expect("pairing request");
        state
            .resolve(pairing, ApprovalResolution::ApproveOnce, now)
            .expect("pairing approved");
        for origin in origins {
            let grant = state
                .request_origin_grant(id, origin, scopes, now)
                .expect("grant request");
            state
                .resolve(grant, ApprovalResolution::ApproveOnce, now)
                .expect("grant approved");
        }
        id
    })
}

#[tokio::test]
async fn observe_enters_a_cross_origin_oopif_in_its_own_world_with_frame_qualified_refs() {
    let cdp = FakeCdp::start_in_sessions("frames-observe", framed_page);
    let observed = observe_frames(&cdp.tab, 100, None)
        .await
        .expect("frames observed");
    let references: Vec<&str> = observed
        .elements
        .iter()
        .map(|element| element.reference.as_str())
        .collect();
    assert_eq!(references, vec!["f1:d.1"]);
    // Only the frame of another origin is entered here; the same-origin child is the page's.
    assert_eq!(observed.frames.len(), 1);
    let frame = &observed.frames[0];
    assert!(frame.entered);
    assert_eq!(frame.frame.as_deref(), Some("f1"));
    assert_eq!(frame.origin.as_deref(), Some(FRAME_ORIGIN));
    assert_eq!(frame.reason, None);
    let evaluations: Vec<Option<String>> = cdp
        .calls_in_sessions()
        .into_iter()
        .filter(|(_, method, _)| method == "Runtime.evaluate")
        .map(|(session, ..)| session)
        .collect();
    assert_eq!(evaluations, vec![Some("S1".to_string())]);
}

#[tokio::test]
async fn a_frame_origin_without_its_own_grant_is_listed_but_never_entered() {
    let cdp = FakeCdp::start_in_sessions("frames-grant", framed_page);
    // The tab's origin is granted; the embedded origin is not.
    let controller =
        controller_with_grants(&[MAIN_ORIGIN], &[GrantScope::Read, GrantScope::Interact]);
    let observed = ADMITTED_CONTROLLER
        .scope(controller, observe_frames(&cdp.tab, 100, None))
        .await
        .expect("observed");
    assert!(observed.elements.is_empty());
    assert_eq!(
        observed.frames[0].reason,
        Some(AutomationLimit::FrameGrantRequired)
    );
    assert!(!observed.frames[0].entered);
    assert!(!cdp
        .methods()
        .iter()
        .any(|method| method == "Runtime.evaluate"));

    // With the frame's own grant the same observe enters it.
    let granted = controller_with_grants(&[MAIN_ORIGIN, FRAME_ORIGIN], &[GrantScope::Read]);
    let observed = ADMITTED_CONTROLLER
        .scope(granted, observe_frames(&cdp.tab, 100, None))
        .await
        .expect("observed");
    assert_eq!(observed.elements.len(), 1);
    // A read grant does not let the agent act inside the frame.
    let act = ADMITTED_CONTROLLER
        .scope(
            granted,
            act_in_frame(
                &cdp.tab,
                "f1",
                "d.1",
                &BrowserAutomationAction::Click {
                    reference: "f1:d.1".into(),
                },
                "x",
            ),
        )
        .await;
    assert_eq!(
        act,
        Err(BrowserError::AutomationUnsupported(
            AutomationLimit::FrameGrantRequired
        ))
    );
    assert!(!cdp
        .methods()
        .iter()
        .any(|method| method.starts_with("Input.")));
}

#[tokio::test]
async fn a_click_in_a_frame_lands_at_its_point_plus_the_frame_offset_in_the_page() {
    let cdp = FakeCdp::start_in_sessions("frames-click", framed_page);
    assert!(cef_engine::set_visible(&cdp.tab, true));
    observe_frames(&cdp.tab, 100, None)
        .await
        .expect("frames observed");
    let click = BrowserAutomationAction::Click {
        reference: "f1:d.1".into(),
    };
    act_in_frame(&cdp.tab, "f1", "d.1", &click, "button\nbutton\nPay")
        .await
        .expect("clicked");
    let presses: Vec<(Option<String>, Value)> = cdp
        .calls_in_sessions()
        .into_iter()
        .filter(|(_, method, _)| method == "Input.dispatchMouseEvent")
        .map(|(session, _, params)| (session, params))
        .collect();
    assert!(!presses.is_empty());
    for (session, event) in &presses {
        // Input goes to the page's own session, which routes it into the frame.
        assert_eq!(session, &None);
        assert_eq!(event["x"], 105.0);
        assert_eq!(event["y"], 206.0);
    }
    assert_eq!(
        point_for_ref(&cdp.tab, "f1:d.1", "button\nbutton\nPay")
            .await
            .expect("point"),
        Some((105.0, 206.0))
    );
}

#[tokio::test]
async fn a_frame_click_on_a_hidden_tab_needs_a_painted_document() {
    // Todo 35: a click into a frame is input to the tab's own widget, which drops it while the
    // hidden tab's document never painted. It is refused typed before any input; once the
    // document painted the same click commits as press and release (no hover move).
    let entries = Arc::new(AtomicU64::new(0));
    let reported = Arc::clone(&entries);
    let cdp = FakeCdp::start_in_sessions("frames-click-hidden", move |session, method, params| {
        if session.is_none() {
            if let Some(reply) = paint_probe(params, reported.load(Ordering::SeqCst)) {
                return reply;
            }
        }
        framed_page(session, method, params)
    });
    assert!(cef_engine::set_visible(&cdp.tab, false));
    observe_frames(&cdp.tab, 100, None)
        .await
        .expect("frames observed");
    let click = BrowserAutomationAction::Click {
        reference: "f1:d.1".into(),
    };
    assert_eq!(
        act_in_frame(&cdp.tab, "f1", "d.1", &click, "button\nbutton\nPay").await,
        Err(BrowserError::AutomationUnsupported(
            AutomationLimit::TabHidden
        ))
    );
    assert!(!cdp
        .methods()
        .iter()
        .any(|method| method.starts_with("Input.")));

    entries.store(2, Ordering::SeqCst);
    act_in_frame(&cdp.tab, "f1", "d.1", &click, "button\nbutton\nPay")
        .await
        .expect("a painted hidden tab's frame click commits");
    let kinds: Vec<String> = cdp
        .calls_in_sessions()
        .into_iter()
        .filter(|(session, method, _)| session.is_none() && method == "Input.dispatchMouseEvent")
        .map(|(_, _, params)| params["type"].as_str().unwrap_or_default().to_string())
        .collect();
    assert_eq!(kinds, ["mousePressed", "mouseReleased"]);
}

#[tokio::test]
async fn an_unknown_frame_key_is_refused_before_anything_runs() {
    let cdp = FakeCdp::start_in_sessions("frames-unknown", framed_page);
    observe_frames(&cdp.tab, 100, None)
        .await
        .expect("frames observed");
    let before = cdp.calls().len();
    let click = BrowserAutomationAction::Click {
        reference: "f9:d.1".into(),
    };
    assert!(matches!(
        act_in_frame(&cdp.tab, "f9", "d.1", &click, "x").await,
        Err(BrowserError::AutomationTargetNotFound(_))
    ));
    assert_eq!(cdp.calls().len(), before);
}

#[tokio::test]
async fn an_engine_without_child_sessions_gets_the_typed_update_limit() {
    let cdp = FakeCdp::start_in_sessions("frames-old-engine", framed_page);
    cdp.set_features(&[]);
    assert!(!frames_supported(&cdp.tab));
    assert_eq!(
        network_list(&cdp.tab, None, false).await,
        Err(BrowserError::AutomationUnsupported(
            AutomationLimit::EngineUpdateRequired
        ))
    );
    assert_eq!(
        cef_engine::devtools_in(
            &cdp.tab,
            Some("S1"),
            "Page.getFrameTree",
            json!({}),
            CALL_TIMEOUT
        )
        .await,
        Err(BrowserError::AutomationUnsupported(
            AutomationLimit::EngineUpdateRequired
        ))
    );
    assert!(
        cdp.calls().is_empty(),
        "nothing reaches an engine that would drop it"
    );
}

#[tokio::test]
async fn an_engine_without_forwarded_events_refuses_event_tools_before_sending() {
    // Child sessions announced, CDP event forwarding not: every tool that waits on an event
    // (the network log, a response body, an intercepted drag) would hang on an engine that
    // drops them, so each is refused with the typed gate before a line is sent.
    let cdp = FakeCdp::start_in_sessions("events-old-engine", |_, _, _| Reply::Ok(json!({})));
    cdp.set_features(&[FEATURE_CDP_SESSIONS]);
    let gate = Some(BrowserError::AutomationUnsupported(
        AutomationLimit::EngineUpdateRequired,
    ));
    assert!(!frames_supported(&cdp.tab));
    assert_eq!(network_list(&cdp.tab, None, false).await.err(), gate);
    assert_eq!(network_body(&cdp.tab, "r1", None).await.err(), gate);
    let (from, to) = (
        DragEnd::Point { x: 1.0, y: 1.0 },
        DragEnd::Point { x: 2.0, y: 2.0 },
    );
    assert_eq!(drag(&cdp.tab, &from, &to).await.err(), gate);
    assert!(cdp.calls().is_empty(), "{:?}", cdp.calls());
    // Every surface gets the code and the typed reason, never a generic error.
    let ipc = crate::ipc::error::IpcError::from(gate.expect("refused"));
    assert_eq!(ipc.code, crate::ipc::error::IpcErrorCode::Unsupported);
    assert_eq!(
        ipc.details,
        Some(json!({ "reason": "engine_update_required" }))
    );
}

/// A request's lifecycle as the engine forwards it once `Network.enable` ran.
fn network_events() -> Vec<(Option<String>, String, Value)> {
    vec![
        (
            None,
            "Network.requestWillBeSent".into(),
            json!({
                "requestId": "1.1", "type": "Fetch", "timestamp": 10.0, "wallTime": 1_700_000_000.0,
                "request": { "url": "https://a.test/api?token=s3cr3t-value&q=ok", "method": "POST",
                             "headers": { "Authorization": "Bearer abc", "Accept": "*/*" } }
            }),
        ),
        (
            None,
            "Network.responseReceived".into(),
            json!({ "requestId": "1.1", "type": "Fetch",
                    "response": { "status": 201, "mimeType": "application/json", "headers": { "Set-Cookie": "sid=1" } } }),
        ),
        (
            None,
            "Network.loadingFinished".into(),
            json!({ "requestId": "1.1", "timestamp": 10.25, "encodedDataLength": 42 }),
        ),
    ]
}

#[tokio::test]
async fn the_network_log_lists_redacted_requests_and_reads_capped_bodies() {
    let cdp = FakeCdp::start_in_sessions("network", |_, method, params| match method {
        "Network.enable" => Reply::Events(network_events(), Box::new(Reply::Ok(json!({})))),
        "Network.getResponseBody" => {
            assert_eq!(params["requestId"], "1.1");
            Reply::Ok(json!({ "body": "hello world", "base64Encoded": false }))
        }
        _ => Reply::Ok(json!({})),
    });
    let listing = network_list(&cdp.tab, None, false).await.expect("listed");
    assert!(listing.started_now);
    assert_eq!(listing.entries.len(), 1);
    let entry = &listing.entries[0];
    assert_eq!(
        (entry.method.as_str(), entry.status, entry.size),
        ("POST", Some(201), Some(42))
    );
    assert_eq!(entry.resource_type.as_deref(), Some("Fetch"));
    assert_eq!(entry.duration_ms, Some(250.0));
    assert!(entry.finished);
    assert!(!entry.url.contains("s3cr3t-value"), "{}", entry.url);
    assert_eq!(entry.request_headers["Authorization"], redact::REDACTED);
    assert_eq!(entry.request_headers["Accept"], "*/*");
    assert_eq!(entry.response_headers["Set-Cookie"], redact::REDACTED);

    // Recording is enabled once per session.
    let again = network_list(&cdp.tab, None, true)
        .await
        .expect("listed again");
    assert!(!again.started_now);
    assert_eq!(
        cdp.methods()
            .iter()
            .filter(|method| *method == "Network.enable")
            .count(),
        1
    );
    assert!(network_list(&cdp.tab, None, false)
        .await
        .expect("cleared")
        .entries
        .is_empty());

    for (session, method, params) in network_events() {
        on_devtools_event(&cdp.tab, session.as_deref(), &method, &params);
    }
    let body = network_body(&cdp.tab, "1.1", Some(5)).await.expect("body");
    assert_eq!(
        (body.body.as_str(), body.size, body.truncated),
        ("hello", 11, true)
    );
    assert!(matches!(
        network_body(&cdp.tab, "nope", None).await,
        Err(BrowserError::AutomationTargetNotFound(_))
    ));
}

#[tokio::test]
async fn the_network_ring_keeps_the_newest_requests() {
    let cdp = FakeCdp::start_in_sessions("network-ring", |_, _, _| Reply::Ok(json!({})));
    network_list(&cdp.tab, None, false)
        .await
        .expect("recording");
    for index in 0..=NETWORK_CAPACITY {
        let params = json!({ "requestId": format!("r{index}"), "request": { "url": "https://a.test/", "method": "GET" } });
        on_devtools_event(&cdp.tab, None, "Network.requestWillBeSent", &params);
    }
    let listing = network_list(&cdp.tab, Some(NETWORK_CAPACITY), false)
        .await
        .expect("listed");
    assert_eq!(listing.dropped, 1);
    assert_eq!(listing.entries.len(), NETWORK_CAPACITY);
    assert_eq!(listing.entries[0].id, "r1");
    let latest = network_list(&cdp.tab, Some(2), false)
        .await
        .expect("latest");
    let ids: Vec<&str> = latest
        .entries
        .iter()
        .map(|entry| entry.id.as_str())
        .collect();
    assert_eq!(
        ids,
        vec![
            format!("r{}", NETWORK_CAPACITY - 1).as_str(),
            format!("r{NETWORK_CAPACITY}").as_str()
        ]
    );
}

#[tokio::test]
async fn an_html5_drag_is_delivered_through_intercepted_drag_events() {
    let cdp = FakeCdp::start_in_sessions("drag", |_, method, params| match method {
        // The page starts an HTML5 drag on the first move with the button held.
        "Input.dispatchMouseEvent" if params["type"] == "mouseMoved" && params["buttons"] == 1 => {
            Reply::Events(
                vec![(
                    None,
                    "Input.dragIntercepted".into(),
                    json!({ "data": { "items": [], "dragOperationsMask": 1 } }),
                )],
                Box::new(Reply::Ok(json!({}))),
            )
        }
        _ => Reply::Ok(json!({})),
    });
    let from = DragEnd::Point { x: 10.0, y: 20.0 };
    let to = DragEnd::Point { x: 110.0, y: 220.0 };
    assert!(drag(&cdp.tab, &from, &to).await.expect("dragged"));
    let calls = cdp.calls();
    assert_eq!(
        calls
            .first()
            .map(|(method, params)| (method.as_str(), params["enabled"].clone())),
        Some(("Input.setInterceptDrags", json!(true)))
    );
    assert_eq!(
        calls
            .last()
            .map(|(method, params)| (method.as_str(), params["enabled"].clone())),
        Some(("Input.setInterceptDrags", json!(false)))
    );
    let drags: Vec<&str> = calls
        .iter()
        .filter(|(method, _)| method == "Input.dispatchDragEvent")
        .map(|(_, params)| params["type"].as_str().unwrap_or_default())
        .collect();
    assert_eq!(drags, vec!["dragEnter", "dragOver", "drop"]);
    let mouse: Vec<&Value> = calls
        .iter()
        .filter(|(method, _)| method == "Input.dispatchMouseEvent")
        .map(|(_, params)| params)
        .collect();
    assert_eq!(
        mouse
            .first()
            .map(|event| (event["x"].clone(), event["y"].clone())),
        Some((json!(10.0), json!(20.0)))
    );
    let release = mouse.last().expect("released");
    assert_eq!(
        (
            release["type"].clone(),
            release["x"].clone(),
            release["y"].clone()
        ),
        (json!("mouseReleased"), json!(110.0), json!(220.0))
    );
}

#[tokio::test]
async fn a_drag_with_a_point_off_the_page_sends_nothing() {
    let cdp = FakeCdp::start_in_sessions("drag-invalid", |_, _, _| Reply::Ok(json!({})));
    let bad = DragEnd::Point {
        x: f64::NAN,
        y: 1.0,
    };
    assert!(matches!(
        drag(&cdp.tab, &bad, &DragEnd::Point { x: 1.0, y: 1.0 }).await,
        Err(BrowserError::AutomationFailed(_))
    ));
    assert!(cdp.calls().is_empty());
}

#[tokio::test]
async fn viewport_emulation_sets_and_clears_metrics_touch_and_user_agent() {
    let cdp = FakeCdp::start_in_sessions("viewport", |_, _, _| Reply::Ok(json!({})));
    let phone = ViewportOverride {
        width: 390,
        height: 844,
        device_scale_factor: Some(3.0),
        mobile: true,
        touch: true,
        user_agent: Some("Mozilla/5.0 (iPhone) Ferryx".into()),
    };
    viewport_set(&cdp.tab, &phone).await.expect("set");
    let too_wide = ViewportOverride {
        width: MAX_VIEWPORT_SIDE + 1,
        ..phone.clone()
    };
    assert!(matches!(
        viewport_set(&cdp.tab, &too_wide).await,
        Err(BrowserError::AutomationFailed(_))
    ));
    viewport_reset(&cdp.tab).await.expect("reset");
    let calls = cdp.calls();
    let methods: Vec<&str> = calls.iter().map(|(method, _)| method.as_str()).collect();
    assert_eq!(
        methods,
        vec![
            "Emulation.setDeviceMetricsOverride",
            "Emulation.setTouchEmulationEnabled",
            "Emulation.setUserAgentOverride",
            "Emulation.clearDeviceMetricsOverride",
            "Emulation.setTouchEmulationEnabled",
            "Emulation.setUserAgentOverride",
        ]
    );
    assert_eq!(
        calls[0].1,
        json!({ "width": 390, "height": 844, "deviceScaleFactor": 3.0, "mobile": true })
    );
    assert_eq!(calls[1].1["enabled"], true);
    assert_eq!(calls[4].1["enabled"], false);
    assert_eq!(calls[5].1["userAgent"], "");
}

#[test]
fn text_mode_refs_of_an_entered_frame_carry_its_key() {
    let text = "Heading\n[d.4] button \"Pay\"\n[frame]";
    assert_eq!(
        prefix_text_refs(text, "f2"),
        "Heading\n[f2:d.4] button \"Pay\"\n[frame]"
    );
}

// --------------------------------------------------------------------------------------------
// T17 (IS-5): the automation matrix - pipe op x engine. Every cell commits or answers one typed
// refusal (T11's `AutomationLimit` tokens); a typed refusal is the correct answer for a gap,
// never a failure. Columns driven here against the stand-in engine: a current CEF engine
// (commits), an engine that predates the CDP features (`engine_update_required`), and the
// system webview (`system_webview`, JS-eval only). The macOS/Windows GUI-host cells are T18's;
// the filled table lives in `.omo/evidence/browser-engine-automation/automation-matrix.md`.
//
// list and lease resolve on the authority surface, not the engine, so their per-engine evidence
// is the admission/lease tests in `service.rs` (`explicit_tab_lease_admission_needs_no_grant_
// and_takes_no_lease`, `explicit_lease_release_and_busy_claim_are_typed_refusals`); the matrix
// doc names them. navigate/read are JS-eval ops: they commit on both engine families
// (`page::eval` / `cef_backend::eval` -> `Runtime.evaluate`, webview eval on a system tab), so
// their evidence here is the same `Runtime.evaluate` commit eval proves, and their per-engine
// grant checks are T6's (`browser::agent::service` read-grant tests).
// --------------------------------------------------------------------------------------------

mod matrix {
    use futures_util::FutureExt;

    use super::super::super::page;
    use super::*;
    use crate::ipc::error::IpcError;

    /// One matrix cell's verdict: the op commits on this engine, or answers the typed refusal
    /// `reason` (an `AutomationLimit` token). Used as an expectation only - the assertions
    /// re-derive the actual verdict from the engine every time.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Cell {
        Commits,
        Refused(AutomationLimit),
    }

    /// A cell is answered with its typed refusal: the IPC error is UNSUPPORTED and its
    /// `details.reason` is exactly the T11 token, never a generic error or a free-text reason.
    fn assert_typed_refusal(result: Result<(), BrowserError>, cell: Cell) {
        let Cell::Refused(limit) = cell else {
            panic!("expected a committing cell, got {result:?}");
        };
        let Err(error) = result else {
            panic!(
                "expected the typed refusal {}, got {result:?}",
                limit.as_token()
            );
        };
        let BrowserError::AutomationUnsupported(actual) = error else {
            panic!(
                "expected AutomationUnsupported({}), got {error:?}",
                limit.as_token()
            );
        };
        assert_eq!(actual, limit);
        let ipc = IpcError::from(error);
        assert_eq!(ipc.code, crate::ipc::error::IpcErrorCode::Unsupported);
        assert_eq!(ipc.details, Some(json!({ "reason": limit.as_token() })));
    }

    /// The stand-in answers every CDP call an engine op needs: the isolated world, a minimal
    /// observe page with one button, the point of that button, and the network log off.
    /// `name` must be unique per test: engine state is process wide, so two tests sharing one
    /// stand-in would record into, re-feature and tear down each other's tab.
    fn matrix_engine(name: &str) -> FakeCdp {
        let cdp = FakeCdp::start(name, |method, params| {
            if let Some(reply) = world(method, 42) {
                return reply;
            }
            match method {
                "Runtime.evaluate" => match op_of(params) {
                    "observe" => evaluated(json!({
                        "ok": true, "url": "https://a.test/", "title": "A", "doc": "d",
                        "elements": [{ "reference": "d.1", "role": "button", "name": "Save", "tagName": "button" }],
                        "frames": [], "text": "button\nbutton\nSave"
                    })),
                    "point" => evaluated(json!({ "ok": true, "point": { "x": 12.0, "y": 34.0 } })),
                    _ => evaluated(json!({ "ok": true })),
                },
                _ => Reply::Ok(json!({})),
            }
        });
        // Every row here is about a tab on screen (a hidden tab's gates have their own tests).
        assert!(crate::browser::cef_engine::set_visible(&cdp.tab, true));
        cdp
    }

    /// The typed refusal each gated op owes on its gap cell, looked up by name so a renamed
    /// limit fails to compile here, not silently in the doc.
    const GATED_CELLS: &[(&str, Cell)] = &[
        ("drag", Cell::Refused(AutomationLimit::SystemWebview)),
        (
            "viewport_set",
            Cell::Refused(AutomationLimit::SystemWebview),
        ),
        (
            "viewport_reset",
            Cell::Refused(AutomationLimit::SystemWebview),
        ),
        (
            "network_list",
            Cell::Refused(AutomationLimit::SystemWebview),
        ),
        (
            "network_body",
            Cell::Refused(AutomationLimit::SystemWebview),
        ),
    ];

    /// Every gate the T11 audit names is a real, distinct AutomationLimit: the system-webview
    /// column refuses with `system_webview`, the old-engine column with `engine_update_required`,
    /// and the doc's tokens are exactly `AutomationLimit::as_token`'s output.
    #[test]
    fn the_typed_refusal_set_is_the_t11_token_set() {
        for (op, cell) in GATED_CELLS {
            let Cell::Refused(limit) = cell else {
                panic!("{op} is a gap cell");
            };
            assert_eq!(
                AutomationLimit::from_token(limit.as_token()),
                Some(*limit),
                "{op}"
            );
        }
        assert_eq!(
            AutomationLimit::EngineUpdateRequired.as_token(),
            "engine_update_required"
        );
        assert_eq!(AutomationLimit::SystemWebview.as_token(), "system_webview");
        // The full T11 set: the doc may name no other token, and each token round-trips.
        let all = [
            AutomationLimit::FrameUnsupported,
            AutomationLimit::FrameGrantRequired,
            AutomationLimit::EngineUpdateRequired,
            AutomationLimit::SystemWebview,
            AutomationLimit::FrameGone,
            AutomationLimit::TabHidden,
        ];
        assert_eq!(GATED_CELLS.len(), 5);
        for limit in all {
            assert!(AutomationLimit::from_token(limit.as_token()).is_some());
        }
    }

    /// CEF column, every op row the engine serves: eval commits (observe/act/eval/read/wait all
    /// ride the same `Runtime.evaluate` commit), observe enters the page, an act on its ref
    /// dispatches trusted input, and viewport emulation sets and resets. On a current engine no
    /// op answers `engine_update_required`.
    #[tokio::test]
    async fn a_current_cef_engine_commits_every_engine_served_row() {
        let cdp = matrix_engine("matrix-current");
        assert!(frames_supported(&cdp.tab), "a current engine stands in");

        // The eval row: one `Runtime.evaluate` commits and its value parses, the exact path
        // eval/read (page-side) and the observe/act scripts all ride.
        let observed = observe_frames(&cdp.tab, 10, None)
            .await
            .expect("observe commits");
        assert!(observed.frames.is_empty());
        let click = BrowserAutomationAction::Click {
            reference: "d.1".into(),
        };
        // A ref-addressed click resolves its point and dispatches trusted mouse input to the
        // tab's own session - the commit T4 pins for CEF on click/fill/key alike.
        crate::browser::agent::cef_backend::act_element(&cdp.tab, &click, "button\nbutton\nSave")
            .await
            .expect("act commits on a current engine");
        assert!(cdp
            .methods()
            .iter()
            .any(|method| method == "Input.dispatchMouseEvent"));
        let evaluations = cdp.expressions();
        assert!(!evaluations.is_empty(), "eval commits on the engine");

        // The viewport rows: set and reset both commit, and nothing was refused.
        let viewport = ViewportOverride {
            width: 1280,
            height: 800,
            device_scale_factor: None,
            mobile: false,
            touch: false,
            user_agent: None,
        };
        viewport_set(&cdp.tab, &viewport)
            .await
            .expect("viewport_set commits");
        viewport_reset(&cdp.tab)
            .await
            .expect("viewport_reset commits");

        // The network rows commit on a current engine (events are forwarded).
        let listing = network_list(&cdp.tab, None, false)
            .await
            .expect("network_list commits");
        assert!(listing.started_now);
        assert!(cdp
            .methods()
            .iter()
            .any(|method| method == "Network.enable"));
    }

    /// Old-engine column: an engine without forwarded CDP events owes the typed
    /// `engine_update_required` on every gated row, before a single line is sent - the rows
    /// that wait on an event would otherwise hang. Viewport needs no event, so it still
    /// commits (T11's audit row).
    #[tokio::test]
    async fn an_old_engine_answers_its_gap_rows_with_engine_update_required() {
        let cdp = matrix_engine("matrix-old");
        cdp.set_features(&[FEATURE_CDP_SESSIONS]);
        let cell = Cell::Refused(AutomationLimit::EngineUpdateRequired);

        assert_typed_refusal(network_list(&cdp.tab, None, false).await.map(|_| ()), cell);
        assert_typed_refusal(network_body(&cdp.tab, "r1", None).await.map(|_| ()), cell);
        let (from, to) = (
            DragEnd::Point { x: 1.0, y: 1.0 },
            DragEnd::Point { x: 2.0, y: 2.0 },
        );
        assert_typed_refusal(drag(&cdp.tab, &from, &to).await.map(|_| ()), cell);
        assert!(
            cdp.calls().is_empty(),
            "no gated row reaches an engine that would drop it: {:?}",
            cdp.calls()
        );

        // The ungated rows still commit on the same engine: eval needs no feature, and
        // viewport emulation rides plain DevTools calls.
        let viewport = ViewportOverride {
            width: 800,
            height: 600,
            device_scale_factor: None,
            mobile: false,
            touch: false,
            user_agent: None,
        };
        viewport_set(&cdp.tab, &viewport)
            .await
            .expect("viewport_set commits without forwarded events");
        assert!(cdp
            .methods()
            .iter()
            .any(|method| method == "Emulation.setDeviceMetricsOverride"));
    }

    /// System-webview column: a tab the engine does not serve has no DevTools pipe, so each
    /// CDP-only row answers the typed `system_webview` refusal on the first poll
    /// (`now_or_never` - no engine call, no timeout to wait out) and the eval-riding rows
    /// (eval/read/navigate/wait) commit through the webview's own evaluate.
    #[test]
    fn a_system_webview_answers_its_gap_rows_with_system_webview_without_waiting() {
        let tab = "matrix-system-webview-tab";
        assert!(!page::is_engine_tab(tab));
        let cell = Cell::Refused(AutomationLimit::SystemWebview);
        let point = |x| DragEnd::Point { x, y: 1.0 };

        assert_eq!(
            page::drag(tab, &point(1.0), &point(2.0))
                .now_or_never()
                .map(|result| result.map_err(|_| ())),
            Some(Err(()))
        );
        assert_typed_refusal(
            page::drag(tab, &point(1.0), &point(2.0))
                .now_or_never()
                .expect("drag resolves on the first poll"),
            cell,
        );
        let viewport = ViewportOverride {
            width: 390,
            height: 844,
            device_scale_factor: None,
            mobile: true,
            touch: true,
            user_agent: None,
        };
        assert_typed_refusal(
            page::viewport_set(tab, &viewport)
                .now_or_never()
                .expect("viewport_set resolves on the first poll"),
            cell,
        );
        assert_typed_refusal(
            page::viewport_reset(tab)
                .now_or_never()
                .expect("viewport_reset resolves on the first poll"),
            cell,
        );
        for result in [
            page::network_list(tab, None, false)
                .now_or_never()
                .expect("network_list resolves on the first poll")
                .map(|_| ()),
            page::network_body(tab, "r1", None)
                .now_or_never()
                .expect("network_body resolves on the first poll")
                .map(|_| ()),
        ] {
            assert_typed_refusal(result, cell);
        }
    }

    /// No cell of the matrix may answer a generic error where a gap exists: the refusal path
    /// of every gated row serializes to UNSUPPORTED with a token from the T11 set, and
    /// `AutomationLimit::from_details` reads it back - the contract the CLI and MCP print.
    #[test]
    fn every_gap_cell_serializes_to_unsupported_with_its_typed_reason() {
        for limit in [
            AutomationLimit::EngineUpdateRequired,
            AutomationLimit::SystemWebview,
            AutomationLimit::TabHidden,
            AutomationLimit::FrameUnsupported,
            AutomationLimit::FrameGrantRequired,
            AutomationLimit::FrameGone,
            AutomationLimit::UiThreadBusy,
            AutomationLimit::InputUnconfirmed,
        ] {
            let ipc = IpcError::from(BrowserError::AutomationUnsupported(limit));
            assert_eq!(ipc.code, crate::ipc::error::IpcErrorCode::Unsupported);
            assert_eq!(
                AutomationLimit::from_details(ipc.details.as_ref()),
                Some(limit),
                "{}",
                limit.as_token()
            );
            let annotated = AutomationLimit::annotate("Unsupported".into(), ipc.details.as_ref());
            assert!(
                annotated.ends_with(&format!("(reason: {})", limit.as_token())),
                "{annotated}"
            );
        }
    }
}
