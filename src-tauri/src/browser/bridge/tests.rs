use super::*;
use crate::browser::manager::BrowserManager;
use std::sync::Arc;

#[test]
fn fallback_reports_unavailable_without_platform_api() {
    let app = tauri::test::mock_app();
    let webview = tauri::WebviewWindowBuilder::new(&app, "bridge-fallback", Default::default())
        .build()
        .expect("mock webview");
    let ctx = BridgeInstallCtx {
        browser_id: "b1".into(),
        manager: Arc::new(BrowserManager::new()),
        sink: Arc::new(|_: &str, _: &str, _: Attestation| {}),
    };
    assert_eq!(
        fallback::install(webview.as_ref(), &ctx),
        TrustedBridgeKind::Unavailable
    );
    let error = tauri::async_runtime::block_on(fallback::eval_in_world(
        webview.as_ref().clone(),
        "1".into(),
    ))
    .expect_err("no world");
    assert!(matches!(error, BrowserError::PlatformUnsupported(_)));
    let error = fallback::add_page_document_start_script(
        webview.as_ref(),
        "1".into(),
        Box::new(|_| panic!("the fallback never answers through the callback")),
    )
    .expect_err("no document-start API");
    assert!(matches!(error, BrowserError::PlatformUnsupported(_)));
}

/// r6 B: the seam reports what the platform callback answered, not that it was queued. tauri's
/// mock webview accepts `with_webview` and never runs the closure, so an engine that never ran
/// the callback must come back as a failure (the old seam said Ok), and the dialog policy then
/// falls back to being applied after each load.
#[test]
fn a_document_start_script_whose_callback_never_ran_is_a_failure() {
    let app = tauri::test::mock_app();
    let webview =
        tauri::WebviewWindowBuilder::new(&app, "bridge-document-start", Default::default())
            .build()
            .expect("mock webview");
    let result = tauri::async_runtime::block_on(add_page_document_start_script(
        webview.as_ref(),
        "1".into(),
    ));
    assert!(result.is_err(), "{result:?}");
}

/// r6 B: an engine that answers inside its callback decides the result.
#[test]
fn a_document_start_answer_is_the_result() {
    tauri::async_runtime::block_on(async {
        let (sender, receiver) = tokio::sync::oneshot::channel();
        sender.send(Ok(())).unwrap();
        assert_eq!(document_start_result(receiver).await, Ok(()));
        let (sender, receiver) = tokio::sync::oneshot::channel();
        sender
            .send(Err(BrowserError::AutomationFailed("rejected".into())))
            .unwrap();
        assert_eq!(
            document_start_result(receiver).await,
            Err(BrowserError::AutomationFailed("rejected".into()))
        );
    });
}
