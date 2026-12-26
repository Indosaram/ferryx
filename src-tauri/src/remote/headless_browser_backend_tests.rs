use super::*;
use crate::remote::activity_lease::ActivityLease;

pub(crate) type FrameSource = Box<dyn Fn(&str) -> Option<HeadlessFrame> + Send + Sync>;

/// An engine that opens no process: tabs, frames, page answers and installs are scripted.
pub(crate) struct FakeEngine {
    readiness: Mutex<Result<(), RemoteBrowserError>>,
    pub(crate) opened: Mutex<Vec<(String, String, (u32, u32))>>,
    pub(crate) closed: Mutex<Vec<String>>,
    events: Mutex<Option<TabEvents>>,
    frame: Mutex<Option<HeadlessFrame>>,
    /// When set, a tab's frame is read from here instead of `frame`.
    pub(crate) frame_source: Mutex<Option<FrameSource>>,
    eval_answer: Mutex<String>,
    /// Optional dynamic script responder used to inspect and answer unified scripts in tests.
    eval_responder: Mutex<Option<Box<dyn Fn(&str) -> String + Send + Sync>>>,
    /// Scripts evaluated on this engine (both page and isolated world), in order.
    eval_scripts: Mutex<Vec<(bool, String)>>,
    /// Held installs wait for this to be sent before they finish.
    install_gate: Mutex<Option<tokio::sync::oneshot::Receiver<()>>>,
    /// When set, every open records the tab and then fails with this.
    pub(crate) open_failure: Mutex<Option<RemoteBrowserError>>,
}

impl FakeEngine {
    pub(crate) fn ready() -> Arc<Self> {
        Self::with_readiness(Ok(()))
    }

    pub(crate) fn with_readiness(readiness: Result<(), RemoteBrowserError>) -> Arc<Self> {
        Arc::new(Self {
            readiness: Mutex::new(readiness),
            opened: Mutex::new(Vec::new()),
            closed: Mutex::new(Vec::new()),
            events: Mutex::new(None),
            frame: Mutex::new(None),
            frame_source: Mutex::new(None),
            eval_answer: Mutex::new("undefined".into()),
            eval_responder: Mutex::new(None),
            eval_scripts: Mutex::new(Vec::new()),
            install_gate: Mutex::new(None),
            open_failure: Mutex::new(None),
        })
    }

    pub(crate) fn emit(&self, event: HeadlessTabEvent) {
        let events = self.events.lock().clone().expect("a tab was opened");
        events(event);
    }

    fn last_tab(&self) -> String {
        self.opened
            .lock()
            .last()
            .expect("a tab was opened")
            .0
            .clone()
    }
}

impl HeadlessEngine for FakeEngine {
    fn readiness(&self) -> Result<(), RemoteBrowserError> {
        self.readiness.lock().clone()
    }

    fn open(
        &self,
        tab: &str,
        url: &str,
        viewport: (u32, u32),
        events: TabEvents,
    ) -> Result<(), RemoteBrowserError> {
        self.opened
            .lock()
            .push((tab.to_string(), url.to_string(), viewport));
        if let Some(failure) = self.open_failure.lock().clone() {
            return Err(failure);
        }
        self.events.lock().get_or_insert(events);
        Ok(())
    }

    fn close(&self, tab: &str) {
        self.closed.lock().push(tab.to_string());
    }

    fn navigate(&self, _tab: &str, _url: &str) -> Result<(), RemoteBrowserError> {
        Ok(())
    }

    fn history(&self, _tab: &str, _forward: bool) -> Result<(), RemoteBrowserError> {
        Ok(())
    }

    fn reload(&self, _tab: &str) -> Result<(), RemoteBrowserError> {
        Ok(())
    }

    fn frame(&self, tab: &str) -> Option<HeadlessFrame> {
        match self.frame_source.lock().as_ref() {
            Some(source) => source(tab),
            None => self.frame.lock().clone(),
        }
    }

    fn evaluate<'a>(
        &'a self,
        _tab: &'a str,
        script: &'a str,
    ) -> BoxFuture<'a, Result<String, RemoteBrowserError>> {
        self.eval_scripts.lock().push((false, script.to_string()));
        let answer = self
            .eval_responder
            .lock()
            .as_ref()
            .map(|f| f(script))
            .unwrap_or_else(|| self.eval_answer.lock().clone());
        Box::pin(async move { Ok(answer) })
    }

    fn evaluate_isolated<'a>(
        &'a self,
        _tab: &'a str,
        script: &'a str,
    ) -> BoxFuture<'a, Result<String, RemoteBrowserError>> {
        self.eval_scripts.lock().push((true, script.to_string()));
        let answer = self
            .eval_responder
            .lock()
            .as_ref()
            .map(|f| f(script))
            .unwrap_or_else(|| self.eval_answer.lock().clone());
        Box::pin(async move { Ok(answer) })
    }

    fn install(
        &self,
        mut on_progress: Box<dyn FnMut(u64, u64) + Send>,
    ) -> BoxFuture<'_, Result<(), InstallError>> {
        let gate = self.install_gate.lock().take();
        Box::pin(async move {
            on_progress(50, 100);
            if let Some(gate) = gate {
                let _ = gate.await;
            }
            on_progress(100, 100);
            *self.readiness.lock() = Ok(());
            Ok(())
        })
    }
}

fn scope() -> DesktopScope {
    headless_scope()
}

#[test]
fn every_os_refuses_an_engine_that_cannot_paint_off_screen() {
    // The published ferryx.2 has no off-screen tabs on any OS (its Linux build exits without an
    // X server and never paints a frame), so it is a typed refusal, not a tab with no frames.
    for installed in ["156.2.0-ferryx.1", "156.2.0-ferryx.2"] {
        assert_eq!(
            engine_readiness(true, Some(installed)),
            Err(RemoteBrowserError::EngineOffscreenUnsupported {
                installed: Some(installed.into()),
                required: "156.2.0-ferryx.3".into(),
            }),
            "{installed}"
        );
    }
    assert_eq!(engine_readiness(true, Some("156.2.0-ferryx.3")), Ok(()));
    // Installing is offered only when the published engine could serve the tab.
    let expected = if engine_install::version_supports_offscreen(engine_install::ENGINE_VERSION) {
        Err(RemoteBrowserError::EngineNotInstalled { installable: true })
    } else {
        Err(RemoteBrowserError::EngineOffscreenUnsupported {
            installed: None,
            required: "156.2.0-ferryx.3".into(),
        })
    };
    assert_eq!(engine_readiness(true, None), expected);
}

#[test]
fn a_platform_with_no_published_engine_is_not_installable() {
    assert_eq!(
        engine_readiness(false, None),
        Err(RemoteBrowserError::EngineNotInstalled { installable: false })
    );
}

#[test]
fn the_refusals_carry_their_typed_codes() {
    use crate::remote::browser_ws::map_remote_browser_error;
    let (code, retryable, _) =
        map_remote_browser_error(&RemoteBrowserError::EngineNotInstalled { installable: true });
    assert_eq!((code, retryable), ("BROWSER_ENGINE_NOT_INSTALLED", false));
    let unsupported = RemoteBrowserError::EngineOffscreenUnsupported {
        installed: Some("156.2.0-ferryx.2".into()),
        required: "156.2.0-ferryx.3".into(),
    };
    let (code, retryable, _) = map_remote_browser_error(&unsupported);
    assert_eq!(
        (code, retryable),
        ("BROWSER_ENGINE_OFFSCREEN_UNSUPPORTED", false)
    );
    assert!(unsupported
        .to_string()
        .contains("requires engine >= 156.2.0-ferryx.3"));
}

#[test]
fn headless_tabs_use_a_profile_no_desktop_tab_uses() {
    let root = Path::new("/data");
    let dir = headless_profile_dir(root);
    assert_eq!(dir, root.join("browser-profiles").join("remote-headless"));
    for desktop_profile in ["default", "private", "work"] {
        assert_ne!(
            dir,
            crate::browser::data_paths::cef_profile_dir(root, desktop_profile)
        );
        assert_ne!(
            dir,
            crate::browser::data_paths::named_profile_dir(root, desktop_profile)
        );
    }
}

#[tokio::test]
async fn a_remote_url_policy_refusal_opens_no_tab() {
    let engine = FakeEngine::ready();
    let backend = HeadlessBrowserBackend::new(engine.clone());
    let lease = ActivityLease::new();
    for url in ["file:///etc/passwd", "javascript:alert(1)"] {
        let refused = backend.open_tab(url, DEFAULT_VIEWPORT, Some(&lease)).await;
        assert!(
            matches!(refused, Err(RemoteBrowserError::SchemeDenied(_))),
            "{url}: {refused:?}"
        );
    }
    assert!(engine.opened.lock().is_empty());
    assert_eq!(
        lease.sockets(),
        0,
        "a refused tab must not keep the host awake"
    );
}

#[tokio::test]
async fn a_missing_or_unfit_engine_is_refused_before_any_tab_opens() {
    for refusal in [
        RemoteBrowserError::EngineNotInstalled { installable: true },
        RemoteBrowserError::EngineOffscreenUnsupported {
            installed: Some("156.2.0-ferryx.2".into()),
            required: "156.2.0-ferryx.3".into(),
        },
    ] {
        let engine = FakeEngine::with_readiness(Err(refusal.clone()));
        let backend = HeadlessBrowserBackend::new(engine.clone());
        let lease = ActivityLease::new();
        let opened = backend
            .open_tab("https://example.com", DEFAULT_VIEWPORT, Some(&lease))
            .await;
        assert_eq!(opened, Err(refusal));
        assert!(engine.opened.lock().is_empty());
        assert!(backend
            .service()
            .list_sessions(&scope())
            .await
            .unwrap()
            .is_empty());
        assert_eq!(lease.sockets(), 0);
        assert_eq!(lease.last_activity(), None, "a refused tab takes no lease");
    }
}

#[tokio::test]
async fn a_live_headless_tab_holds_the_awake_lease_until_it_closes() {
    let engine = FakeEngine::ready();
    let backend = HeadlessBrowserBackend::new(engine.clone());
    let lease = ActivityLease::new();
    let opened = backend
        .open_tab("https://example.com", (100, 5000), Some(&lease))
        .await
        .expect("tab opens");
    assert!(is_headless_browser_id(&opened.browser_id));
    assert_eq!(lease.sockets(), 1);
    let (_, url, viewport) = engine.opened.lock()[0].clone();
    assert_eq!(url, "https://example.com/");
    assert_eq!(viewport, (MIN_VIEWPORT_SIDE, MAX_CAPTURE_EDGE));
    let listed = backend.service().list_sessions(&scope()).await.unwrap();
    assert_eq!(
        listed
            .iter()
            .map(|s| s.browser_id.as_str())
            .collect::<Vec<_>>(),
        [opened.browser_id.as_str()]
    );

    backend
        .close_tab(&opened.browser_id)
        .await
        .expect("tab closes");
    assert_eq!(lease.sockets(), 0);
    assert_eq!(engine.closed.lock().len(), 1);
    assert!(backend
        .service()
        .list_sessions(&scope())
        .await
        .unwrap()
        .is_empty());
    let closed_again = backend.close_tab(&opened.browser_id).await;
    assert_eq!(
        closed_again,
        Err(RemoteBrowserError::NotFound(opened.browser_id.clone()))
    );
}

#[tokio::test]
async fn an_engine_close_ends_the_tab_and_its_lease() {
    let engine = FakeEngine::ready();
    let backend = HeadlessBrowserBackend::new(engine.clone());
    let lease = ActivityLease::new();
    let opened = backend
        .open_tab("https://example.com", DEFAULT_VIEWPORT, Some(&lease))
        .await
        .unwrap();
    let tab = engine.last_tab();
    engine.emit(HeadlessTabEvent::Address {
        tab: tab.clone(),
        url: "https://example.org/".into(),
    });
    let state = backend
        .service()
        .get_state(&opened.browser_id, &scope())
        .await
        .unwrap();
    assert_eq!(state.url.as_deref(), Some("https://example.org/"));

    engine.emit(HeadlessTabEvent::Closed { tab });
    assert_eq!(lease.sockets(), 0);
    assert!(matches!(
        backend
            .service()
            .get_state(&opened.browser_id, &scope())
            .await,
        Err(RemoteBrowserError::NotFound(_))
    ));
}

#[tokio::test]
async fn a_read_command_runs_without_a_lease_and_a_mutation_needs_its_fences() {
    let engine = FakeEngine::ready();
    let backend = HeadlessBrowserBackend::new(engine.clone());
    let lease = ActivityLease::new();
    let opened = backend
        .open_tab("https://example.com", DEFAULT_VIEWPORT, Some(&lease))
        .await
        .unwrap();
    let command = |name: &str| BrowserCommandContext {
        browser_id: opened.browser_id.clone(),
        command: name.into(),
        params: Some(serde_json::json!({ "url": "https://example.org" })),
        document_generation: None,
        browser_instance_id: None,
        desktop_epoch: None,
        lease_epoch: None,
        device_id: None,
        connection_id: None,
    };
    let state = backend
        .service()
        .execute_command(command("getState"))
        .await
        .unwrap();
    assert_eq!(state.value.unwrap()["url"], "https://example.com/");
    assert!(matches!(
        backend.service().execute_command(command("navigate")).await,
        Err(RemoteBrowserError::Forbidden(_))
    ));
}

#[test]
fn a_frame_is_encoded_as_negotiated_and_scaled_to_fit() {
    // 2x1 BGRA: one red pixel, one blue pixel.
    let frame = HeadlessFrame {
        width: 2,
        height: 1,
        bgra: vec![0, 0, 255, 255, 255, 0, 0, 255],
    };
    let png = encode_frame(&frame, SnapshotOptions::png()).unwrap();
    assert_eq!((png.width, png.height), (2, 1));
    let decoded = image::load_from_memory(&png.bytes).unwrap().to_rgb8();
    assert_eq!(decoded.get_pixel(0, 0).0, [255, 0, 0]);
    assert_eq!(decoded.get_pixel(1, 0).0, [0, 0, 255]);

    let scaled = encode_frame(
        &frame,
        SnapshotOptions {
            format: SnapshotFormat::Jpeg { quality: 80 },
            max_width: Some(1),
            max_height: None,
        },
    )
    .unwrap();
    assert_eq!((scaled.width, scaled.height), (1, 1));
    assert!(scaled.bytes.starts_with(&[0xFF, 0xD8]));

    let torn = HeadlessFrame {
        width: 2,
        height: 2,
        bgra: vec![0; 8],
    };
    assert!(encode_frame(&torn, SnapshotOptions::png()).is_err());
}

#[tokio::test]
async fn a_viewer_frame_comes_from_the_tabs_off_screen_copy() {
    let engine = FakeEngine::ready();
    let source = HeadlessFrameSource {
        engine: engine.clone(),
    };
    assert!(source
        .capture_snapshot("browser-x", SnapshotOptions::png())
        .await
        .is_err());
    *engine.frame.lock() = Some(HeadlessFrame {
        width: 4,
        height: 2,
        bgra: vec![128; 32],
    });
    let snapshot = source
        .capture_snapshot("browser-x", SnapshotOptions::png())
        .await
        .unwrap();
    assert_eq!((snapshot.width, snapshot.height), (4, 2));
}

#[tokio::test]
async fn an_install_reports_progress_and_a_second_one_is_busy() {
    let engine = FakeEngine::with_readiness(Err(RemoteBrowserError::EngineNotInstalled {
        installable: true,
    }));
    let (release, gate) = tokio::sync::oneshot::channel();
    *engine.install_gate.lock() = Some(gate);
    let backend = HeadlessBrowserBackend::new(engine.clone());
    let (progress_tx, mut progress) = tokio::sync::mpsc::unbounded_channel();
    let (finished_tx, finished) = tokio::sync::oneshot::channel();
    backend
        .start_install(
            Box::new(move |received: u64, total: u64| {
                let _ = progress_tx.send((received, total));
            }),
            Box::new(move |result: Result<(), InstallError>| {
                let _ = finished_tx.send(result);
            }),
        )
        .unwrap();
    assert_eq!(progress.recv().await, Some((50, 100)));
    assert_eq!(
        backend.install_status(),
        EngineInstallStatus {
            installing: true,
            last: None,
        }
    );
    assert!(matches!(
        backend.start_install(
            Box::new(|_: u64, _: u64| {}),
            Box::new(|_: Result<(), InstallError>| {})
        ),
        Err(InstallError::Busy)
    ));
    release.send(()).unwrap();
    assert_eq!(finished.await.unwrap(), Ok(()));
    // A client that missed both events reads the outcome here.
    assert_eq!(
        backend.install_status(),
        EngineInstallStatus {
            installing: false,
            last: Some(Ok(())),
        }
    );
    assert_eq!(progress.recv().await, Some((100, 100)));
    assert_eq!(backend.readiness().await, Ok(()));
}

/// The desktop app's browser as the daemon reaches it: available or not, one tab `gui-1`.
struct FakeDesktop {
    available: bool,
}

impl RemoteBrowserBackend for FakeDesktop {
    fn list_sessions<'a>(
        &'a self,
        _scope: &'a DesktopScope,
    ) -> BoxFuture<'a, Result<Vec<RemoteBrowserSessionSummary>, RemoteBrowserError>> {
        let available = self.available;
        Box::pin(async move {
            if !available {
                return Err(RemoteBrowserError::Unavailable("no app".into()));
            }
            Ok(vec![RemoteBrowserSessionSummary {
                browser_id: "gui-1".into(),
                title: None,
                url: None,
                visible: true,
            }])
        })
    }

    fn identify_session<'a>(
        &'a self,
        _scope: &'a DesktopScope,
    ) -> BoxFuture<'a, Result<Option<RemoteBrowserSessionSummary>, RemoteBrowserError>> {
        Box::pin(async move { Ok(None) })
    }

    fn get_state<'a>(
        &'a self,
        browser_id: &'a str,
        _scope: &'a DesktopScope,
    ) -> BoxFuture<'a, Result<BrowserRemoteState, RemoteBrowserError>> {
        Box::pin(async move { Err(RemoteBrowserError::NotFound(browser_id.to_string())) })
    }

    fn execute_command(
        &self,
        _ctx: BrowserCommandContext,
    ) -> BoxFuture<'_, Result<BrowserCommandResult, RemoteBrowserError>> {
        Box::pin(async move {
            Ok(BrowserCommandResult {
                success: true,
                value: Some(serde_json::json!({ "from": "desktop" })),
            })
        })
    }

    fn heartbeat_driver<'a>(
        &'a self,
        _device_id: &'a str,
        _connection_id: &'a str,
        _subscription_id: &'a str,
        _lease_epoch: u64,
    ) -> BoxFuture<'a, Result<(), RemoteBrowserError>> {
        Box::pin(async move { Err(RemoteBrowserError::Unavailable("no app".into())) })
    }

    fn capabilities(&self) -> BoxFuture<'_, BrowserCapabilities> {
        let available = self.available;
        Box::pin(async move {
            BrowserCapabilities {
                browser_available: available,
                supported_formats: vec!["jpeg".into()],
                supported_commands: vec!["snapshot".into()],
                max_edge: 1024,
                max_fps: 30,
            }
        })
    }
}

#[tokio::test]
async fn the_daemon_serves_the_desktop_browser_while_attached_and_headless_tabs_always() {
    let engine = FakeEngine::ready();
    let headless = HeadlessBrowserBackend::new(engine.clone());
    let lease = ActivityLease::new();
    let tab = headless
        .open_tab("https://example.com", DEFAULT_VIEWPORT, Some(&lease))
        .await
        .unwrap();
    let get_state = |browser_id: &str| BrowserCommandContext {
        browser_id: browser_id.into(),
        command: "getState".into(),
        params: None,
        document_generation: None,
        browser_instance_id: None,
        desktop_epoch: None,
        lease_epoch: None,
        device_id: None,
        connection_id: None,
    };

    let attached = DaemonBrowserBackend::new(
        Arc::new(FakeDesktop { available: true }),
        Arc::clone(&headless),
    );
    assert_eq!(
        attached.capabilities().await.max_edge,
        1024,
        "the desktop app's browser is served"
    );
    let listed: Vec<_> = attached
        .list_sessions(&scope())
        .await
        .unwrap()
        .into_iter()
        .map(|s| s.browser_id)
        .collect();
    assert_eq!(listed, ["gui-1".to_string(), tab.browser_id.clone()]);
    let desktop = attached.execute_command(get_state("gui-1")).await.unwrap();
    assert_eq!(desktop.value.unwrap()["from"], "desktop");
    let own = attached
        .execute_command(get_state(&tab.browser_id))
        .await
        .unwrap();
    assert_eq!(own.value.unwrap()["browserId"], tab.browser_id.as_str());

    let detached = DaemonBrowserBackend::new(
        Arc::new(FakeDesktop { available: false }),
        Arc::clone(&headless),
    );
    let capabilities = detached.capabilities().await;
    assert!(capabilities.browser_available);
    assert_eq!(
        capabilities.max_edge, MAX_CAPTURE_EDGE,
        "the headless browser is served"
    );
    let listed: Vec<_> = detached
        .list_sessions(&scope())
        .await
        .unwrap()
        .into_iter()
        .map(|s| s.browser_id)
        .collect();
    assert_eq!(listed, [tab.browser_id.clone()]);
    assert!(detached
        .execute_command(get_state(&tab.browser_id))
        .await
        .is_ok());
}

/// The socket names its own subscription id when it claims and renews, not the one the backend
/// gave the viewer, so the claim is what ties that id to a headless tab.
#[tokio::test]
async fn a_headless_tab_lease_is_renewed_without_a_desktop_app() {
    let headless = HeadlessBrowserBackend::new(FakeEngine::ready());
    let lease = ActivityLease::new();
    let tab = headless
        .open_tab("https://example.com", DEFAULT_VIEWPORT, Some(&lease))
        .await
        .unwrap();
    let detached = DaemonBrowserBackend::new(
        Arc::new(FakeDesktop { available: false }),
        Arc::clone(&headless),
    );
    detached
        .claim_driver(&tab.browser_id, "device", "connection", "socket-sub", 1)
        .await
        .unwrap();
    assert_eq!(
        detached
            .heartbeat_driver("device", "connection", "socket-sub", 1)
            .await,
        Ok(())
    );
}

#[tokio::test]
async fn an_unfit_engine_reports_the_headless_browser_unavailable() {
    let headless = HeadlessBrowserBackend::new(FakeEngine::with_readiness(Err(
        RemoteBrowserError::EngineOffscreenUnsupported {
            installed: Some("156.2.0-ferryx.2".into()),
            required: "156.2.0-ferryx.3".into(),
        },
    )));
    let detached = DaemonBrowserBackend::new(Arc::new(FakeDesktop { available: false }), headless);
    assert!(!detached.capabilities().await.browser_available);
}

/// A tab the engine fails to open leaves nothing behind: no session, no engine-side tab and no
/// awake lease, not even one taken and dropped again.
#[tokio::test]
async fn a_failed_open_closes_the_engine_tab_and_never_takes_the_lease() {
    let engine = FakeEngine::ready();
    *engine.open_failure.lock() = Some(RemoteBrowserError::ExecutionFailed("no engine".into()));
    let backend = HeadlessBrowserBackend::new(engine.clone());
    let lease = ActivityLease::new();
    let opened = backend
        .open_tab("https://example.com", DEFAULT_VIEWPORT, Some(&lease))
        .await;
    assert!(matches!(
        opened,
        Err(RemoteBrowserError::ExecutionFailed(_))
    ));
    let tab = engine.last_tab();
    assert_eq!(*engine.closed.lock(), [tab]);
    assert!(backend
        .service()
        .list_sessions(&scope())
        .await
        .unwrap()
        .is_empty());
    assert_eq!(lease.sockets(), 0);
    assert_eq!(lease.last_activity(), None);
}

/// Only a headless tab this backend opened can be closed through it.
#[tokio::test]
async fn closing_an_id_the_backend_does_not_own_is_not_found() {
    let engine = FakeEngine::ready();
    let backend = HeadlessBrowserBackend::new(engine.clone());
    for browser_id in ["gui-1", "headless-unknown"] {
        assert_eq!(
            backend.close_tab(browser_id).await,
            Err(RemoteBrowserError::NotFound(browser_id.into()))
        );
    }
    assert!(engine.closed.lock().is_empty());
}

/// A desktop app that attaches publishes its own workspace scope. The headless tabs opened
/// before it stay listed, readable, commandable and closable under that scope, so none leaks.
#[tokio::test]
async fn headless_tabs_outlive_a_desktop_attaching_with_its_own_scope() {
    let engine = FakeEngine::ready();
    let headless = HeadlessBrowserBackend::new(engine.clone());
    let lease = ActivityLease::new();
    let tab = headless
        .open_tab("https://example.com", DEFAULT_VIEWPORT, Some(&lease))
        .await
        .unwrap();
    let attached = DaemonBrowserBackend::new(
        Arc::new(FakeDesktop { available: true }),
        Arc::clone(&headless),
    );
    let desktop_scope = DesktopScope {
        workspace_id: "ws-1".into(),
        worktree_slug: "main".into(),
    };
    let listed: Vec<_> = attached
        .list_sessions(&desktop_scope)
        .await
        .unwrap()
        .into_iter()
        .map(|s| s.browser_id)
        .collect();
    assert_eq!(listed, ["gui-1".to_string(), tab.browser_id.clone()]);
    let state = attached
        .get_state(&tab.browser_id, &desktop_scope)
        .await
        .unwrap();
    assert_eq!(state.browser_id, tab.browser_id);
    let command = BrowserCommandContext {
        browser_id: tab.browser_id.clone(),
        command: "getState".into(),
        ..BrowserCommandContext::default()
    };
    let own = attached.execute_command(command).await.unwrap();
    assert_eq!(own.value.unwrap()["browserId"], tab.browser_id.as_str());

    headless.close_tab(&tab.browser_id).await.unwrap();
    assert_eq!(*engine.closed.lock(), [engine.last_tab()]);
    assert_eq!(lease.sockets(), 0);
    let listed = attached.list_sessions(&desktop_scope).await.unwrap();
    assert_eq!(listed.len(), 1, "only the desktop's own tab is left");
}

/// Headless remote commands (`snapshot` in elements and text mode, `click`, `fill`, `keypress`,
/// `insertText`, `scroll`, `eval`) execute through the unified `observe.js` + `daemon_host`
/// automation path rather than maintaining duplicate private scripts.
#[cfg(all(
    feature = "desktop",
    any(target_os = "windows", target_os = "macos", target_os = "linux")
))]
#[tokio::test]
async fn headless_commands_delegate_through_unified_observe_and_cdp_path_without_private_scripts() {
    let engine = FakeEngine::ready();
    *engine.eval_responder.lock() = Some(Box::new(|script: &str| {
        if script.contains(r#""mode":"text""#) {
            return serde_json::json!({
                "ok": true,
                "url": "https://example.com/",
                "title": "Example",
                "elements": [{
                    "ref": "d1.1",
                    "role": "button",
                    "name": "Continue",
                    "tag": "button",
                }],
                "text": "[d1.1] button \"Continue\"",
                "truncated": false,
                "frames": [],
            })
            .to_string();
        }
        if script.contains(r#""op":"observe""#) {
            return serde_json::json!({
                "ok": true,
                "url": "https://example.com/",
                "title": "Example",
                "elements": [{
                    "ref": "d1.1",
                    "role": "button",
                    "name": "Continue",
                    "tag": "button",
                }],
                "truncated": false,
                "frames": [],
            })
            .to_string();
        }
        if script.contains(r#""op":"act""#) {
            return serde_json::json!({ "ok": true }).to_string();
        }
        if script == "2 + 2" {
            return "4".into();
        }
        "true".into()
    }));

    let backend = HeadlessBrowserBackend::new(engine.clone());
    let tab = backend
        .open_tab("https://example.com", DEFAULT_VIEWPORT, None)
        .await
        .unwrap();
    let svc = backend.service();
    svc.claim_driver(&tab.browser_id, "dev-1", "conn-1", "sub-1", 1)
        .await
        .unwrap();

    let cmd = |name: &str, params: Option<serde_json::Value>| BrowserCommandContext {
        browser_id: tab.browser_id.clone(),
        command: name.into(),
        params,
        document_generation: None,
        browser_instance_id: None,
        desktop_epoch: None,
        lease_epoch: Some(1),
        device_id: Some("dev-1".into()),
        connection_id: Some("conn-1".into()),
    };

    // Snapshot (elements mode) uses observe.js isolated-world script, not AUTOMATION_SNAPSHOT_SCRIPT.
    let snap = svc
        .execute_command(cmd("snapshot", None))
        .await
        .expect("snapshot succeeds")
        .value
        .unwrap();
    let snap_id = snap["snapshotId"].as_str().unwrap().to_string();
    let map_rev = snap["mapRevision"].as_u64().unwrap();
    assert_eq!(snap["elements"][0]["ref"], "d1.1");

    // Snapshot (text mode) now works on headless tabs via the unified observe path.
    let text_snap = svc
        .execute_command(cmd("snapshot", Some(serde_json::json!({ "mode": "text" }))))
        .await
        .expect("text snapshot succeeds")
        .value
        .unwrap();
    assert!(
        text_snap["text"]
            .as_str()
            .unwrap_or_default()
            .contains("Continue"),
        "{text_snap}"
    );

    // Click and fill by reference resolve through unified observe.js act script (isolated world).
    svc.execute_command(cmd(
        "click",
        Some(serde_json::json!({
            "reference": "d1.1",
            "snapshotId": snap_id,
            "mapRevision": map_rev,
        })),
    ))
    .await
    .expect("click succeeds");

    svc.execute_command(cmd(
        "fill",
        Some(serde_json::json!({
            "reference": "d1.1",
            "value": "hello",
            "snapshotId": snap_id,
            "mapRevision": map_rev,
        })),
    ))
    .await
    .expect("fill succeeds");

    // Eval also works through the unified path.
    let eval_res = svc
        .execute_command(cmd("eval", Some(serde_json::json!({ "script": "2 + 2" }))))
        .await
        .expect("eval succeeds")
        .value
        .unwrap();
    assert_eq!(eval_res["result"], "4");

    // Verify all snapshot/act calls used the isolated unified observe.js script and never the
    // retired private AUTOMATION_SNAPSHOT_SCRIPT (`querySelectorAll('a[href], button`).
    let scripts = engine.eval_scripts.lock().clone();
    assert!(
        scripts
            .iter()
            .any(|(isolated, s)| *isolated && s.contains(r#""op":"observe""#)),
        "expected isolated observe.js call"
    );
    assert!(
        scripts
            .iter()
            .any(|(isolated, s)| *isolated && s.contains(r#""op":"act""#)),
        "expected isolated observe.js act call"
    );
    assert!(
        !scripts
            .iter()
            .any(|(_, s)| s.contains("querySelectorAll('a[href], button")),
        "private AUTOMATION_SNAPSHOT_SCRIPT must not run"
    );
}
