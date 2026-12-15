//! Frames, the network log, drags and viewport emulation against a stand-in engine
//! ([`FakeCdp`]) that answers CDP calls and forwards CDP events the way the real engine does.

use std::time::Instant;

use serde_json::{json, Value};

use super::super::fake_cdp::{evaluated, op_of, FakeCdp, Reply};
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
