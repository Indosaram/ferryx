//! Integration tests pairing `browser::agent::page` with `crate::ipc::browser` command
//! executors and inspection operations. Kept in `ferryx` because they drive `crate::ipc::browser`.

use std::sync::Arc;

use serde_json::{json, Value};

use super::fake_cdp::{evaluated, op_of, world, FakeCdp, Reply};
use crate::browser::model::{
    BrowserAutomationAction, BrowserAutomationRequest, BrowserWaitCondition, CreateBrowserRequest,
};
use crate::browser::BrowserManager;
use crate::ipc::browser::{browser_automation_act, browser_automation_snapshot};
use crate::ipc::error::IpcErrorCode;

const SAVE: &str = "button\nbutton\nSave";

fn mock_app() -> tauri::App<tauri::test::MockRuntime> {
    tauri::test::mock_builder()
        .build(tauri::test::mock_context(tauri::test::noop_assets()))
        .expect("mock app")
}

/// A browser session whose id is `browser_id` (the stand-in engine's tab when it serves one).
fn session(manager: &BrowserManager, browser_id: &str) -> crate::browser::BrowserState {
    manager
        .register_session(CreateBrowserRequest {
            browser_id: Some(browser_id.into()),
            workspace_id: None,
            worktree_path: None,
            url: "https://fixture.test/form".into(),
            profile: None,
            zoom_factor: None,
            bounds: None,
            visible: Some(true),
        })
        .expect("register session")
}

/// The fixture page as observe.js reports it: a Save button and an email box, with a token
/// in the title and the URL that the snapshot must not carry.
fn observation() -> Value {
    json!({
        "ok": true,
        "url": "https://fixture.test/form?token=abc123secret",
        "title": "Form ghp_abcdefghijklmnopqrstuvwxyz0123",
        "doc": "d1",
        "elements": [
            { "reference": "d1.1", "role": "button", "name": "Save", "tagName": "button" },
            { "reference": "d1.2", "role": "textbox", "name": "Email", "tagName": "input" }
        ],
        "frames": [],
        "truncated": false
    })
}

/// An engine tab has no webview, so a viewer's input must go to the engine.
#[tokio::test]
async fn remote_input_reaches_an_engine_tab() {
    use crate::ipc::browser::GuiBrowserCommandExecutor;
    use crate::remote::browser_backend::{BrowserCommandContext, BrowserCommandExecutor};
    let app = mock_app();
    let manager = Arc::new(BrowserManager::new());
    let cdp = FakeCdp::start("page-remote-input", |_, _| {
        evaluated(json!(r#"{"ok":true}"#))
    });
    session(&manager, &cdp.tab);
    let executor = GuiBrowserCommandExecutor::new(app.handle().clone(), Arc::clone(&manager));
    for (command, params) in [
        ("click", json!({ "u": 0.5, "v": 0.5 })),
        (
            "scroll",
            json!({ "u": 0.5, "v": 0.5, "deltaX": 0, "deltaY": 40 }),
        ),
        ("insertText", json!({ "text": "typed" })),
        ("keypress", json!({ "key": "Enter" })),
    ] {
        let before = cdp.expressions().len();
        executor
            .execute(BrowserCommandContext {
                browser_id: cdp.tab.clone(),
                command: command.into(),
                params: Some(params),
                ..Default::default()
            })
            .await
            .unwrap_or_else(|error| panic!("{command}: {error:?}"));
        assert_eq!(cdp.expressions().len(), before + 1, "{command}");
    }
}

#[tokio::test]
async fn snapshot_then_act_on_an_engine_tab_runs_isolated_with_trusted_input() {
    let app = mock_app();
    let manager = Arc::new(BrowserManager::new());
    let checks = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let sampled = Arc::clone(&checks);
    let cdp = FakeCdp::start("page-flow", move |method, params| {
        world(method, 21).unwrap_or_else(|| match (method, op_of(params)) {
            ("Runtime.evaluate", "observe") => evaluated(observation()),
            ("Runtime.evaluate", "point") => {
                evaluated(json!({ "ok": true, "point": { "x": 10.0, "y": 20.0 } }))
            }
            // The postcondition is not met before the click and met after it.
            ("Runtime.evaluate", "check") => {
                let seen = sampled.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                evaluated(json!({ "ok": true, "matched": seen > 0 }))
            }
            ("Runtime.evaluate", other) => panic!("unexpected {other} script"),
            _ => Reply::Ok(json!({})),
        })
    });
    let state = session(&manager, &cdp.tab);
    // A tab on screen: its click is the full move, press and release.
    assert!(crate::browser::cef_engine::set_visible(&cdp.tab, true));

    let snapshot = browser_automation_snapshot(app.handle().clone(), &manager, cdp.tab.clone())
        .await
        .unwrap();
    assert!(snapshot.isolated);
    assert_eq!(snapshot.generation, state.generation);
    assert_eq!(snapshot.elements.len(), 2);
    assert_eq!(
        (
            snapshot.elements[0].reference.as_str(),
            snapshot.elements[0].name.as_str()
        ),
        ("d1.1", "Save")
    );
    assert!(!snapshot.url.contains("abc123secret"), "{}", snapshot.url);
    assert!(!snapshot.title.contains("ghp_"), "{}", snapshot.title);
    assert!(cdp.expressions()[0].contains(r#""isolated":true"#));
    assert_eq!(
        manager
            .observed_ref(&cdp.tab, state.generation, "d1.1")
            .unwrap(),
        SAVE
    );

    let outcome = browser_automation_act(
        app.handle().clone(),
        &manager,
        BrowserAutomationRequest {
            browser_id: cdp.tab.clone(),
            generation: snapshot.generation,
            action: BrowserAutomationAction::Click {
                reference: "d1.1".into(),
            },
            postcondition: Some(BrowserWaitCondition::Text {
                text: "Saved".into(),
            }),
        },
    )
    .await
    .unwrap();
    assert!(outcome.dispatched);
    assert_eq!(outcome.applied, Some(true));
    let ops: Vec<&str> = cdp
        .calls()
        .iter()
        .filter(|(method, _)| method == "Runtime.evaluate")
        .map(|(_, params)| op_of(params))
        .collect();
    assert_eq!(ops, ["observe", "check", "point", "check"]);
    assert!(cdp
        .calls()
        .iter()
        .filter(|(method, _)| method == "Runtime.evaluate")
        .all(|(_, params)| params["contextId"] == 21));
    assert_eq!(
        cdp.methods()
            .iter()
            .filter(|method| *method == "Input.dispatchMouseEvent")
            .count(),
        3
    );
    assert!(cdp.expressions()[2].contains(&serde_json::to_string(SAVE).unwrap()));
}

#[tokio::test]
async fn a_postcondition_already_shown_reports_no_applied() {
    let app = mock_app();
    let manager = Arc::new(BrowserManager::new());
    let cdp = FakeCdp::start("page-already", |method, params| {
        world(method, 22).unwrap_or_else(|| match op_of(params) {
            "observe" => evaluated(observation()),
            "check" => evaluated(json!({ "ok": true, "matched": true })),
            _ => evaluated(json!({ "ok": true })),
        })
    });
    session(&manager, &cdp.tab);
    let snapshot = browser_automation_snapshot(app.handle().clone(), &manager, cdp.tab.clone())
        .await
        .unwrap();
    let outcome = browser_automation_act(
        app.handle().clone(),
        &manager,
        BrowserAutomationRequest {
            browser_id: cdp.tab.clone(),
            generation: snapshot.generation,
            action: BrowserAutomationAction::Fill {
                reference: "d1.2".into(),
                value: "a@b.test".into(),
            },
            postcondition: Some(BrowserWaitCondition::UrlContains {
                fragment: "/form".into(),
            }),
        },
    )
    .await
    .unwrap();
    assert!(outcome.dispatched);
    assert_eq!(
        outcome.applied, None,
        "a state the page already showed proves nothing"
    );
    let ops: Vec<&str> = cdp
        .calls()
        .iter()
        .filter(|(method, _)| method == "Runtime.evaluate")
        .map(|(_, params)| op_of(params))
        .collect();
    assert_eq!(ops, ["observe", "check", "act"]);
    assert!(cdp.expressions()[2].contains(r#""expect":"input\ntextbox\n""#));
}

#[tokio::test]
async fn a_ref_from_a_stale_snapshot_never_reaches_the_page() {
    let app = mock_app();
    let manager = Arc::new(BrowserManager::new());
    let cdp = FakeCdp::start("page-stale", |method, params| {
        world(method, 23).unwrap_or_else(|| match op_of(params) {
            "observe" => evaluated(observation()),
            _ => panic!("a stale ref must not touch the page"),
        })
    });
    session(&manager, &cdp.tab);
    let snapshot = browser_automation_snapshot(app.handle().clone(), &manager, cdp.tab.clone())
        .await
        .unwrap();
    let request =
        |generation: u64, reference: &str, postcondition: Option<BrowserWaitCondition>| {
            BrowserAutomationRequest {
                browser_id: cdp.tab.clone(),
                generation,
                action: BrowserAutomationAction::Click {
                    reference: reference.into(),
                },
                postcondition,
            }
        };

    // A ref the observe never issued.
    let unknown = browser_automation_act(
        app.handle().clone(),
        &manager,
        request(snapshot.generation, "d1.99", None),
    )
    .await
    .expect_err("unknown ref");
    assert_eq!(unknown.code, IpcErrorCode::BrowserInvalidReference);
    // A postcondition that would run a script is refused before anything else.
    let scripted = browser_automation_act(
        app.handle().clone(),
        &manager,
        request(
            snapshot.generation,
            "d1.1",
            Some(BrowserWaitCondition::Function {
                script: "true".into(),
            }),
        ),
    )
    .await
    .expect_err("script postcondition");
    assert_eq!(scripted.code, IpcErrorCode::BrowserAutomationFailed);

    // The tab reloaded after the snapshot: its refs are stale.
    manager.begin_reload(&cdp.tab).unwrap();
    let stale = browser_automation_act(
        app.handle().clone(),
        &manager,
        request(snapshot.generation, "d1.1", None),
    )
    .await
    .expect_err("stale snapshot");
    assert_eq!(stale.code, IpcErrorCode::BrowserStaleRef);
    let current = manager.get_state(&cdp.tab).unwrap().generation;
    let unobserved = browser_automation_act(
        app.handle().clone(),
        &manager,
        request(current, "d1.1", None),
    )
    .await
    .expect_err("nothing observed in the new document");
    assert_eq!(unobserved.code, IpcErrorCode::BrowserInvalidReference);

    assert_eq!(cdp.expressions().len(), 1, "only the observe ran");
    assert!(!cdp
        .methods()
        .iter()
        .any(|method| method.starts_with("Input.")));
}

#[tokio::test]
async fn a_node_replaced_since_the_observe_fails_as_stale_in_the_page() {
    let app = mock_app();
    let manager = Arc::new(BrowserManager::new());
    let cdp = FakeCdp::start("page-replaced", |method, params| {
        world(method, 24).unwrap_or_else(|| match op_of(params) {
            "observe" => evaluated(observation()),
            _ => evaluated(json!({ "ok": false, "code": "changed", "message": "the element changed since the observe; observe again" })),
        })
    });
    session(&manager, &cdp.tab);
    let snapshot = browser_automation_snapshot(app.handle().clone(), &manager, cdp.tab.clone())
        .await
        .unwrap();
    let error = browser_automation_act(
        app.handle().clone(),
        &manager,
        BrowserAutomationRequest {
            browser_id: cdp.tab.clone(),
            generation: snapshot.generation,
            action: BrowserAutomationAction::Click {
                reference: "d1.1".into(),
            },
            postcondition: None,
        },
    )
    .await
    .expect_err("changed node");
    assert_eq!(error.code, IpcErrorCode::BrowserStaleRef);
    assert!(!cdp
        .methods()
        .iter()
        .any(|method| method.starts_with("Input.")));
}

#[tokio::test]
async fn an_untargeted_act_on_an_engine_tab_is_trusted_input_on_every_os() {
    let app = mock_app();
    let manager = Arc::new(BrowserManager::new());
    let cdp = FakeCdp::start("page-keys", |_, params| match op_of(params) {
        "page" if params.get("expression").is_some() => {
            Reply::Ok(json!({ "result": { "type": "string", "value": "ok" } }))
        }
        _ => Reply::Ok(json!({})),
    });
    assert!(crate::browser::cef_engine::set_visible(&cdp.tab, true));
    let state = session(&manager, &cdp.tab);
    let request = |action: BrowserAutomationAction, generation: u64| BrowserAutomationRequest {
        browser_id: cdp.tab.clone(),
        generation,
        action,
        postcondition: None,
    };
    let enter = || BrowserAutomationAction::Keypress {
        key: "Enter".into(),
    };
    let outcome = browser_automation_act(
        app.handle().clone(),
        &manager,
        request(enter(), state.generation),
    )
    .await
    .unwrap();
    assert!(outcome.dispatched && outcome.applied.is_none());
    let scroll = BrowserAutomationAction::Scroll {
        reference: None,
        x: None,
        y: Some(300),
    };
    browser_automation_act(
        app.handle().clone(),
        &manager,
        request(scroll, state.generation),
    )
    .await
    .unwrap();
    assert_eq!(
        cdp.methods(),
        [
            "Input.dispatchKeyEvent",
            "Input.dispatchKeyEvent",
            "Runtime.evaluate"
        ]
    );
    // The scroll script is a page script, not an agent one.
    assert!(cdp.calls()[2].1.get("contextId").is_none());

    let stale = browser_automation_act(
        app.handle().clone(),
        &manager,
        request(enter(), state.generation + 1),
    )
    .await
    .expect_err("wrong generation");
    assert_eq!(stale.code, IpcErrorCode::BrowserStaleRef);
    assert_eq!(cdp.calls().len(), 3);
}

#[tokio::test]
async fn agent_inspection_ops_on_an_engine_tab_reach_the_engine_not_a_webview() {
    use crate::ipc::browser::{
        browser_get_dialogs, browser_set_dialog_policy, console_browser_session,
        cookies_browser_session, storage_browser_session_extended, BrowserCookieParams,
        BrowserStorageParams,
    };
    let app = mock_app();
    let manager = Arc::new(BrowserManager::new());
    let cdp = FakeCdp::start("page-inspect", |method, params| match method {
        "Network.getCookies" => Reply::Ok(json!({ "cookies": [
            { "name": "sid", "value": "httponly", "httpOnly": true, "domain": "fixture.test", "path": "/" }
        ] })),
        "Runtime.evaluate" => {
            let expression = params["expression"].as_str().unwrap_or_default();
            let value = if expression.contains("__FERRYX_BROWSER_CONSOLE__ ||") {
                json!(r#"[{"level":"error","text":"boom","atMs":1}]"#)
            } else if expression.contains("__FERRYX_BROWSER_DIALOGS__ ||") {
                json!("[]")
            } else if expression.contains("localStorage") {
                json!("v1")
            } else {
                return Reply::Ok(json!({ "result": { "type": "undefined" } }));
            };
            Reply::Ok(json!({ "result": { "type": "string", "value": value } }))
        }
        _ => Reply::Ok(json!({})),
    });
    session(&manager, &cdp.tab);

    let console = console_browser_session(app.handle(), &manager, &cdp.tab, false, false)
        .await
        .unwrap();
    assert_eq!((console.len(), console[0].text.as_str()), (1, "boom"));
    let cookies = cookies_browser_session(
        app.handle(),
        &manager,
        &cdp.tab,
        BrowserCookieParams {
            action: "list",
            name: None,
            value: None,
            domain: None,
            path: None,
        },
    )
    .await
    .unwrap();
    assert_eq!(
        (cookies[0].name.as_str(), cookies[0].value.as_str()),
        ("sid", "httponly")
    );
    let stored = storage_browser_session_extended(
        app.handle(),
        &manager,
        &cdp.tab,
        BrowserStorageParams {
            kind: "local",
            action: "get",
            key: Some("k"),
            value: None,
            clear_all: false,
            url: None,
            domain: None,
        },
    )
    .await
    .unwrap();
    assert!(stored.is_some());
    browser_set_dialog_policy(app.handle(), &manager, &cdp.tab, "auto-accept")
        .await
        .unwrap();
    assert!(browser_get_dialogs(app.handle(), &manager, &cdp.tab)
        .await
        .unwrap()
        .is_empty());
    // A bad cookie write is refused before the engine is asked anything.
    let before = cdp.calls().len();
    let refused = cookies_browser_session(
        app.handle(),
        &manager,
        &cdp.tab,
        BrowserCookieParams {
            action: "set",
            name: Some("a;b"),
            value: None,
            domain: None,
            path: None,
        },
    )
    .await
    .expect_err("a forbidden character");
    assert_eq!(refused.code, IpcErrorCode::InvalidArgument);
    assert_eq!(cdp.calls().len(), before);
    assert!(cdp
        .methods()
        .contains(&"Page.addScriptToEvaluateOnNewDocument".to_string()));
}
