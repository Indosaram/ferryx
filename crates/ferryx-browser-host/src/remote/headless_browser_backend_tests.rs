pub use super::fake_engine::{FakeEngine, FrameSource};
use super::*;
use ferryx_power::activity_lease::ActivityLease;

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
    use super::super::browser_ws::map_remote_browser_error;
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
        sequence: 1,
        bgra: Arc::new(vec![0, 0, 255, 255, 255, 0, 0, 255]),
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
        sequence: 2,
        bgra: Arc::new(vec![0; 8]),
    };
    assert!(encode_frame(&torn, SnapshotOptions::png()).is_err());

    let overflow = HeadlessFrame {
        width: u32::MAX,
        height: u32::MAX,
        sequence: 3,
        bgra: Arc::new(Vec::new()),
    };
    assert!(encode_frame(&overflow, SnapshotOptions::png()).is_err());

    let zero_dim = HeadlessFrame {
        width: 0,
        height: 10,
        sequence: 4,
        bgra: Arc::new(Vec::new()),
    };
    assert!(encode_frame(&zero_dim, SnapshotOptions::png()).is_err());
}

#[test]
#[ignore = "10WH benchmark"]
fn bench_10wh_encode_frame_4k_png() {
    let (width, height) = (3840u32, 2160u32);
    let mut bgra = vec![0u8; (width as usize) * (height as usize) * 4];
    for (idx, px) in bgra.chunks_exact_mut(4).enumerate() {
        let x = idx % (width as usize);
        let y = idx / (width as usize);
        // Synthetic UI-like page with solid panels and subtle gradient bands.
        px[0] = ((x / 16) % 256) as u8;
        px[1] = ((y / 16) % 256) as u8;
        px[2] = (((x / 32) ^ (y / 32)) % 256) as u8;
        px[3] = 255;
    }
    let frame = HeadlessFrame {
        width,
        height,
        sequence: 1,
        bgra: Arc::new(bgra),
    };

    let t0 = std::time::Instant::now();
    let png = encode_frame(&frame, SnapshotOptions::png()).expect("4k png");
    let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
    assert_eq!((png.width, png.height), (width, height));
    assert!(png.bytes.starts_with(b"\x89PNG\r\n\x1a\n"));
    println!(
        "10WH_BENCH headless_encode_frame_4k_png bytes={} elapsed_ms={elapsed_ms:.2}",
        png.bytes.len()
    );
}

#[tokio::test]
async fn a_viewer_frame_comes_from_the_tabs_off_screen_copy() {
    let engine = FakeEngine::ready();
    let source = HeadlessFrameSource::new(engine.clone());
    assert!(source
        .capture_snapshot("browser-x", SnapshotOptions::png())
        .await
        .is_err());
    *engine.frame.lock() = Some(HeadlessFrame {
        width: 4,
        height: 2,
        sequence: 1,
        bgra: Arc::new(vec![128; 32]),
    });
    let snapshot = source
        .capture_snapshot("browser-x", SnapshotOptions::png())
        .await
        .unwrap();
    assert_eq!((snapshot.width, snapshot.height), (4, 2));
}

#[tokio::test]
async fn headless_frame_source_caches_static_frames_and_reencodes_on_change() {
    let engine = FakeEngine::ready();
    let source = HeadlessFrameSource::new(engine.clone());

    *engine.frame.lock() = Some(HeadlessFrame {
        width: 8,
        height: 4,
        sequence: 1,
        bgra: Arc::new(vec![90; 8 * 4 * 4]),
    });

    let opts_q70 = SnapshotOptions::jpeg(70).with_bounds(8, 4);
    let first = source
        .capture_snapshot("tab-cache", opts_q70)
        .await
        .unwrap();
    assert_eq!(source.encode_count(), 1);

    // Static page (same sequence + same options): skips encode_frame completely.
    for _ in 0..5 {
        let again = source
            .capture_snapshot("tab-cache", opts_q70)
            .await
            .unwrap();
        assert_eq!(again, first);
    }
    assert_eq!(
        source.encode_count(),
        1,
        "unchanged sequence + options must hit the encoded frame cache"
    );

    // Quality change forces a fresh encode.
    let opts_q50 = SnapshotOptions::jpeg(50).with_bounds(8, 4);
    let _ = source
        .capture_snapshot("tab-cache", opts_q50)
        .await
        .unwrap();
    assert_eq!(source.encode_count(), 2);

    // Dimension bounds change forces a fresh encode.
    let opts_small = SnapshotOptions::jpeg(50).with_bounds(4, 2);
    let small = source
        .capture_snapshot("tab-cache", opts_small)
        .await
        .unwrap();
    assert_eq!((small.width, small.height), (4, 2));
    assert_eq!(source.encode_count(), 3);

    // Format change (PNG) forces a fresh encode.
    let png_v1 = source
        .capture_snapshot("tab-cache", SnapshotOptions::png())
        .await
        .unwrap();
    assert_eq!(source.encode_count(), 4);

    // New sequence from a paint invalidates cache and re-encodes new pixels.
    *engine.frame.lock() = Some(HeadlessFrame {
        width: 8,
        height: 4,
        sequence: 2,
        bgra: Arc::new(vec![200; 8 * 4 * 4]),
    });
    let png_v2 = source
        .capture_snapshot("tab-cache", SnapshotOptions::png())
        .await
        .unwrap();
    assert_eq!(source.encode_count(), 5);
    assert_ne!(png_v1.bytes, png_v2.bytes);

    // Unversioned frame (sequence == 0) never serves stale cached bytes.
    *engine.frame.lock() = Some(HeadlessFrame {
        width: 8,
        height: 4,
        sequence: 0,
        bgra: Arc::new(vec![40; 8 * 4 * 4]),
    });
    let _ = source
        .capture_snapshot("tab-cache", SnapshotOptions::png())
        .await
        .unwrap();
    let _ = source
        .capture_snapshot("tab-cache", SnapshotOptions::png())
        .await
        .unwrap();
    assert_eq!(source.encode_count(), 7);

    // Disappearing tab clears cache and returns an error.
    *engine.frame.lock() = None;
    assert!(source
        .capture_snapshot("tab-cache", SnapshotOptions::png())
        .await
        .is_err());
}

#[test]
#[ignore = "10WH benchmark"]
fn bench_headless_frame_source_125_ticks() {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("tokio runtime");
    let (w, h) = (2560u32, 1600u32);
    let mut bgra = vec![255u8; (w * h * 4) as usize];
    for (i, px) in bgra.chunks_exact_mut(4).enumerate() {
        px[0] = (i % 251) as u8;
        px[1] = ((i / 2560) % 251) as u8;
        px[2] = ((i * 7) % 251) as u8;
    }
    let bgra = Arc::new(bgra);
    let opts = SnapshotOptions::jpeg(70).with_bounds(1280, 800);

    // 1. Static 125 ticks (10 s @ 12.5 FPS): 1 encode + 124 cache hits.
    let engine = FakeEngine::ready();
    *engine.frame.lock() = Some(HeadlessFrame {
        width: w,
        height: h,
        sequence: 1,
        bgra: Arc::clone(&bgra),
    });
    let source = HeadlessFrameSource::new(engine.clone());
    let t_static = std::time::Instant::now();
    let mut static_bytes = 0usize;
    rt.block_on(async {
        for _ in 0..125 {
            let snap = source.capture_snapshot("bench-tab", opts).await.unwrap();
            static_bytes += snap.bytes.len();
        }
    });
    let dt_static = t_static.elapsed();
    assert_eq!(source.encode_count(), 1);

    // 2. Mixed 125 ticks (10 active paints + 115 static ticks).
    let engine_mixed = FakeEngine::ready();
    let source_mixed = HeadlessFrameSource::new(engine_mixed.clone());
    let t_mixed = std::time::Instant::now();
    rt.block_on(async {
        let mut seq = 0u64;
        for tick in 0..125 {
            if tick % 13 == 0 {
                seq += 1;
                *engine_mixed.frame.lock() = Some(HeadlessFrame {
                    width: w,
                    height: h,
                    sequence: seq,
                    bgra: Arc::clone(&bgra),
                });
            }
            let _ = source_mixed
                .capture_snapshot("bench-tab", opts)
                .await
                .unwrap();
        }
    });
    let dt_mixed = t_mixed.elapsed();

    eprintln!(
        "10WH_BENCH headless_frame_source_125_ticks static_125_ms={:.3} static_encodes={} static_avg_bytes={} mixed_10active_115static_ms={:.3} mixed_encodes={}",
        dt_static.as_secs_f64() * 1000.0,
        source.encode_count(),
        static_bytes / 125,
        dt_mixed.as_secs_f64() * 1000.0,
        source_mixed.encode_count(),
    );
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
                    "reference": "d1.1",
                    "role": "button",
                    "name": "Continue",
                    "tagName": "button",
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
                    "reference": "d1.1",
                    "role": "button",
                    "name": "Continue",
                    "tagName": "button",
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

    let instance_id = backend
        .manager()
        .get_instance_id(&tab.browser_id)
        .expect("instance_id");
    let desktop_epoch = backend.remote_service().desktop_epoch().to_string();
    let generation = backend
        .manager()
        .get_state(&tab.browser_id)
        .expect("tab state")
        .generation
        .to_string();

    let cmd = |name: &str, params: Option<serde_json::Value>| BrowserCommandContext {
        browser_id: tab.browser_id.clone(),
        command: name.into(),
        params,
        document_generation: Some(generation.clone()),
        browser_instance_id: Some(instance_id.clone()),
        desktop_epoch: Some(desktop_epoch.clone()),
        lease_epoch: Some("1".into()),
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

#[tokio::test]
async fn distinct_profile_ids_open_their_cef_profile_dirs_and_create_owner_locks() {
    let root = tempfile::tempdir().unwrap();
    let engine = FakeEngine::ready();
    engine.profile_pids.lock().insert("work".into(), 7001);
    engine.profile_pids.lock().insert("personal".into(), 7002);

    let backend = HeadlessBrowserBackend::with_data_root(engine.clone(), root.path().to_path_buf());
    backend.set_profile_dir_override("work", "dir-work");
    backend.set_profile_dir_override("personal", "dir-personal");

    let work_tab = backend
        .open_tab_in_profile(
            OpenHeadlessTabRequest {
                url: "https://work.example.com".into(),
                viewport: Some(DEFAULT_VIEWPORT),
                profile_id: Some("work".into()),
                tab_id: Some("tab-w1".into()),
                origin_engine: None,
                is_agent_tab: false,
            },
            None,
            BrowserSecurityContext::Remote,
        )
        .await
        .expect("work tab opens");

    let personal_tab = backend
        .open_tab_in_profile(
            OpenHeadlessTabRequest {
                url: "https://personal.example.com".into(),
                viewport: Some(DEFAULT_VIEWPORT),
                profile_id: Some("personal".into()),
                tab_id: Some("tab-p1".into()),
                origin_engine: None,
                is_agent_tab: false,
            },
            None,
            BrowserSecurityContext::Remote,
        )
        .await
        .expect("personal tab opens");

    let work_dir = crate::browser::data_paths::cef_profile_dir(root.path(), "dir-work");
    let personal_dir = crate::browser::data_paths::cef_profile_dir(root.path(), "dir-personal");
    assert_eq!(work_tab.profile_dir.as_deref(), Some(work_dir.as_path()));
    assert_eq!(
        personal_tab.profile_dir.as_deref(),
        Some(personal_dir.as_path())
    );
    assert_eq!(work_tab.login_state, LoginState::Shared);
    assert_eq!(personal_tab.login_state, LoginState::Shared);
    assert_eq!(backend.owned_profile_ids(), ["personal", "work"]);
    assert_eq!(backend.profile_engine_pid("work"), Some(7001));
    assert_eq!(backend.profile_engine_pid("personal"), Some(7002));

    let work_lock = inspect_profile_lock(&work_dir)
        .unwrap()
        .expect("work ferryx-owner.lock created");
    assert_eq!(work_lock.owner, ProfileOwnerKind::Daemon);
    assert_eq!(work_lock.pid, std::process::id());
    assert_eq!(work_lock.engine_pid, Some(7001));

    let personal_lock = inspect_profile_lock(&personal_dir)
        .unwrap()
        .expect("personal ferryx-owner.lock created");
    assert_eq!(personal_lock.owner, ProfileOwnerKind::Daemon);
    assert_eq!(personal_lock.engine_pid, Some(7002));

    // Verify FakeEngine received each profile's exact cef_profile_dir.
    let opened = engine.opened_profiles.lock().clone();
    assert_eq!(opened.len(), 2);
    assert_eq!(opened[0].0, "work");
    assert_eq!(opened[0].1, work_dir);
    assert_eq!(opened[1].0, "personal");
    assert_eq!(opened[1].1, personal_dir);

    // Closing the last tab in `work` stops its engine and releases its lock without touching `personal`.
    backend
        .close_tab(&work_tab.state.browser_id)
        .await
        .expect("work tab closes");
    assert_eq!(inspect_profile_lock(&work_dir).unwrap(), None);
    assert!(inspect_profile_lock(&personal_dir).unwrap().is_some());
    assert_eq!(engine.stopped_profiles.lock().as_slice(), ["work"]);
    assert!(work_dir.is_dir(), "profile dir must never be deleted");
}

#[tokio::test]
async fn handover_to_desktop_closes_idle_daemon_profile_and_releases_lock() {
    let root = tempfile::tempdir().unwrap();
    let engine = FakeEngine::ready();
    let backend = HeadlessBrowserBackend::with_data_root(engine.clone(), root.path().to_path_buf());
    backend.set_app_seen_override(Some(AppSeenState::Aware));

    let opened = backend
        .open_tab_in_profile(
            OpenHeadlessTabRequest {
                url: "https://example.com".into(),
                viewport: Some(DEFAULT_VIEWPORT),
                profile_id: Some("work".into()),
                tab_id: Some("tab-1".into()),
                origin_engine: None,
                is_agent_tab: false,
            },
            None,
            BrowserSecurityContext::Remote,
        )
        .await
        .unwrap();
    let work_dir = crate::browser::data_paths::cef_profile_dir(root.path(), "work");
    assert_eq!(
        inspect_profile_lock(&work_dir).unwrap().unwrap().owner,
        ProfileOwnerKind::Daemon
    );

    // Handover succeeds immediately because there is no driver lease, agent lease, viewer, or
    // unsaved form input.
    let result = backend.request_profile_handover("work").await.unwrap();
    assert_eq!(
        result,
        ProfileHandoverResult::HandedOver {
            profile_id: "work".into(),
            closed_browser_ids: vec![opened.state.browser_id.clone()],
            closed_tab_ids: vec!["tab-1".into()],
        }
    );
    assert_eq!(engine.stopped_profiles.lock().as_slice(), ["work"]);
    assert_eq!(inspect_profile_lock(&work_dir).unwrap(), None);
    assert!(backend.owned_profile_ids().is_empty());

    // Desktop can immediately take ownership of the profile directory.
    let desktop_lock =
        ProfileOwnerLock::try_acquire(&work_dir, ProfileOwnerKind::Desktop, Some(8888))
            .expect("desktop acquires lock immediately after handover");
    assert_eq!(desktop_lock.record().owner, ProfileOwnerKind::Desktop);
    assert_eq!(desktop_lock.record().engine_pid, Some(8888));

    // While desktop holds the lock, a daemon open in the same profile is refused with ProfileInUse.
    let refused = backend
        .open_tab_in_profile(
            OpenHeadlessTabRequest {
                url: "https://example.com".into(),
                viewport: Some(DEFAULT_VIEWPORT),
                profile_id: Some("work".into()),
                tab_id: None,
                origin_engine: None,
                is_agent_tab: false,
            },
            None,
            BrowserSecurityContext::Remote,
        )
        .await;
    assert_eq!(
        refused,
        Err(RemoteBrowserError::ProfileInUse {
            profile_id: "work".into(),
            owner: "desktop".into(),
        })
    );
}

#[tokio::test]
async fn handover_stays_with_daemon_while_blocked_and_emits_ready_once_cleared() {
    let root = tempfile::tempdir().unwrap();
    let engine = FakeEngine::ready();
    let backend = HeadlessBrowserBackend::with_data_root(engine.clone(), root.path().to_path_buf());
    backend.set_app_seen_override(Some(AppSeenState::Aware));

    let ready_events: Arc<Mutex<Vec<(String, serde_json::Value)>>> =
        Arc::new(Mutex::new(Vec::new()));
    let sink_events = Arc::clone(&ready_events);
    backend.set_event_sink(Arc::new(move |event, payload| {
        sink_events.lock().push((event.to_string(), payload));
    }));

    let agent_leased_tabs: Arc<Mutex<HashSet<String>>> = Arc::new(Mutex::new(HashSet::new()));
    let lease_probe = Arc::clone(&agent_leased_tabs);
    backend.set_agent_lease_checker(Some(Arc::new(move |browser_id: &str| {
        lease_probe.lock().contains(browser_id)
    })));

    let opened = backend
        .open_tab_in_profile(
            OpenHeadlessTabRequest {
                url: "https://example.com".into(),
                viewport: Some(DEFAULT_VIEWPORT),
                profile_id: Some("work".into()),
                tab_id: Some("tab-busy".into()),
                origin_engine: None,
                is_agent_tab: false,
            },
            None,
            BrowserSecurityContext::Remote,
        )
        .await
        .unwrap();
    let browser_id = opened.state.browser_id.clone();
    let tab_label = opened.state.webview_label.clone();
    let work_dir = crate::browser::data_paths::cef_profile_dir(root.path(), "work");
    let svc = backend.service();

    // 1. Arm all 4 blockers simultaneously: driver lease, agent lease, active viewer, unsaved form.
    let (viewer_sub, _, _, _) = svc
        .subscribe_viewer(&browser_id, "phone-1", "viewer-1", None)
        .await
        .unwrap();
    svc.claim_driver(&browser_id, "phone-1", "conn-1", "driver-sub-1", 1)
        .await
        .unwrap();
    agent_leased_tabs.lock().insert(browser_id.clone());
    engine.unsaved_form_tabs.lock().insert(tab_label.clone());

    let res = backend.request_profile_handover("work").await.unwrap();
    match res {
        ProfileHandoverResult::InUse {
            profile_id,
            blocking_tabs,
        } => {
            assert_eq!(profile_id, "work");
            assert_eq!(blocking_tabs.len(), 1);
            assert_eq!(blocking_tabs[0].browser_id, browser_id);
            assert_eq!(blocking_tabs[0].tab_id.as_deref(), Some("tab-busy"));
            assert_eq!(
                blocking_tabs[0].reasons,
                vec![
                    HandoverBlockReason::DriverLease,
                    HandoverBlockReason::AgentLease,
                    HandoverBlockReason::ActiveViewer,
                    HandoverBlockReason::UnsavedFormInput,
                ]
            );
        }
        other => panic!("expected InUse with all 4 blockers, got {other:?}"),
    }
    assert!(
        inspect_profile_lock(&work_dir).unwrap().is_some(),
        "daemon must keep profile lock while InUse"
    );
    assert!(ready_events.lock().is_empty());

    // 2. Clear driver lease -> still blocked by agent lease, viewer, unsaved form.
    svc.release_driver("driver-sub-1", 1).await.unwrap();
    assert!(ready_events.lock().is_empty());

    // 3. Clear active viewer -> still blocked by agent lease and unsaved form.
    svc.unsubscribe_viewer(&browser_id, &viewer_sub)
        .await
        .unwrap();
    assert!(ready_events.lock().is_empty());

    // 4. Clear agent lease -> still blocked by unsaved form.
    agent_leased_tabs.lock().remove(&browser_id);
    backend.reevaluate_pending_handovers().await;
    assert!(ready_events.lock().is_empty());

    // 5. Clear unsaved form input -> last blocker cleared, `browserProfileHandoverReady` fires!
    engine.unsaved_form_tabs.lock().remove(&tab_label);
    backend.reevaluate_pending_handovers().await;
    assert_eq!(
        ready_events.lock().as_slice(),
        [(
            BROWSER_PROFILE_HANDOVER_READY_EVENT.to_string(),
            serde_json::json!({ "profileId": "work" }),
        )]
    );

    // 6. Desktop now retries handover and takes over cleanly.
    let handed_over = backend.request_profile_handover("work").await.unwrap();
    assert_eq!(
        handed_over,
        ProfileHandoverResult::HandedOver {
            profile_id: "work".into(),
            closed_browser_ids: vec![browser_id],
            closed_tab_ids: vec!["tab-busy".into()],
        }
    );
    assert_eq!(inspect_profile_lock(&work_dir).unwrap(), None);
}

#[tokio::test]
async fn desktop_quit_does_not_start_any_daemon_engine_until_first_headless_request() {
    let root = tempfile::tempdir().unwrap();
    let engine = FakeEngine::ready();
    let backend = HeadlessBrowserBackend::with_data_root(engine.clone(), root.path().to_path_buf());
    backend.set_app_seen_override(Some(AppSeenState::Aware));

    // Simulate desktop attaching and then quitting.
    let desktop_guard = backend.track_attached_desktop(true);
    assert!(engine.opened.lock().is_empty());
    assert!(backend.owned_profile_ids().is_empty());

    drop(desktop_guard);

    // Daemon MUST NOT spawn any engine eagerly on desktop quit.
    assert!(engine.opened.lock().is_empty());
    assert!(engine.opened_profiles.lock().is_empty());
    assert!(backend.owned_profile_ids().is_empty());

    // First headless request starts the engine lazily.
    let opened = backend
        .open_tab_in_profile(
            OpenHeadlessTabRequest {
                url: "https://example.com".into(),
                viewport: Some(DEFAULT_VIEWPORT),
                profile_id: Some("default".into()),
                tab_id: None,
                origin_engine: None,
                is_agent_tab: false,
            },
            None,
            BrowserSecurityContext::Remote,
        )
        .await
        .unwrap();
    assert_eq!(opened.effective_profile_id, "default");
    assert_eq!(engine.opened_profiles.lock().len(), 1);
    assert_eq!(backend.owned_profile_ids(), ["default"]);
}

#[tokio::test]
async fn app_seen_and_unannounced_desktop_and_system_webview_rules_are_enforced() {
    let root = tempfile::tempdir().unwrap();
    let engine = FakeEngine::ready();
    let backend = HeadlessBrowserBackend::with_data_root(engine.clone(), root.path().to_path_buf());

    // 1. Fresh headless-only machine (`appSeen == None`, no legacy desktop data) -> real profile, shared.
    let fresh = backend
        .open_tab_in_profile(
            OpenHeadlessTabRequest {
                url: "https://example.com".into(),
                viewport: Some(DEFAULT_VIEWPORT),
                profile_id: Some("work".into()),
                tab_id: None,
                origin_engine: None,
                is_agent_tab: false,
            },
            None,
            BrowserSecurityContext::Remote,
        )
        .await
        .unwrap();
    assert_eq!(fresh.effective_profile_id, "work");
    assert_eq!(
        fresh.profile_dir,
        Some(crate::browser::data_paths::cef_profile_dir(
            root.path(),
            "work"
        ))
    );
    assert_eq!(fresh.login_state, LoginState::Shared);
    backend.close_tab(&fresh.state.browser_id).await.unwrap();

    // 2. `appSeen == Old` -> falls back to `remote-headless` and reports `Separate`.
    backend.set_app_seen_override(Some(AppSeenState::Old));
    let old_tab = backend
        .open_tab_in_profile(
            OpenHeadlessTabRequest {
                url: "https://example.com".into(),
                viewport: Some(DEFAULT_VIEWPORT),
                profile_id: Some("work".into()),
                tab_id: None,
                origin_engine: None,
                is_agent_tab: false,
            },
            None,
            BrowserSecurityContext::Remote,
        )
        .await
        .unwrap();
    assert_eq!(old_tab.effective_profile_id, HEADLESS_PROFILE_ID);
    assert_eq!(old_tab.profile_dir, Some(headless_profile_dir(root.path())));
    assert_eq!(old_tab.login_state, LoginState::Separate);
    backend.close_tab(&old_tab.state.browser_id).await.unwrap();

    // 3. `appSeen == Aware` + `bundled_app_lock_aware == true`, BUT an unannounced desktop app
    // attaches -> MUST still count as `Old` and fall back to `remote-headless` (`Separate`)!
    backend.set_app_seen_override(Some(AppSeenState::Aware));
    backend.set_bundled_app_lock_aware(true);
    let old_app_guard = backend.track_attached_desktop(false);
    let unannounced_tab = backend
        .open_tab_in_profile(
            OpenHeadlessTabRequest {
                url: "https://example.com".into(),
                viewport: Some(DEFAULT_VIEWPORT),
                profile_id: Some("work".into()),
                tab_id: None,
                origin_engine: None,
                is_agent_tab: false,
            },
            None,
            BrowserSecurityContext::Remote,
        )
        .await
        .unwrap();
    assert_eq!(unannounced_tab.effective_profile_id, HEADLESS_PROFILE_ID);
    assert_eq!(
        unannounced_tab.profile_dir,
        Some(headless_profile_dir(root.path()))
    );
    assert_eq!(unannounced_tab.login_state, LoginState::Separate);
    backend
        .close_tab(&unannounced_tab.state.browser_id)
        .await
        .unwrap();
    drop(old_app_guard);

    // 4. Once unannounced app detaches and `appSeen == Aware`, real profile opens again (`Shared`),
    // while a system-webview origin tab opens in the Chromium profile with `loginState: Separate`.
    let webview_origin = backend
        .open_tab_in_profile(
            OpenHeadlessTabRequest {
                url: "https://example.com".into(),
                viewport: Some(DEFAULT_VIEWPORT),
                profile_id: Some("work".into()),
                tab_id: None,
                origin_engine: Some(BrowserEngine::System),
                is_agent_tab: false,
            },
            None,
            BrowserSecurityContext::Remote,
        )
        .await
        .unwrap();
    assert_eq!(webview_origin.effective_profile_id, "work");
    assert_eq!(
        webview_origin.profile_dir,
        Some(crate::browser::data_paths::cef_profile_dir(
            root.path(),
            "work"
        ))
    );
    assert_eq!(webview_origin.login_state, LoginState::Separate);
}

#[tokio::test]
async fn legacy_remote_headless_profile_lists_as_headless_only_when_non_empty_and_never_deleted() {
    let root = tempfile::tempdir().unwrap();
    let engine = FakeEngine::ready();
    let backend = HeadlessBrowserBackend::with_data_root(engine.clone(), root.path().to_path_buf());

    // Absent -> only Default listed.
    let before = backend.list_profiles().await;
    assert_eq!(before.len(), 1);
    assert_eq!(before[0].id, "default");

    // Empty remote-headless dir -> still not listed.
    let legacy_dir = headless_profile_dir(root.path());
    std::fs::create_dir_all(&legacy_dir).unwrap();
    let empty_list = backend.list_profiles().await;
    assert!(
        !empty_list.iter().any(|p| p.id == HEADLESS_PROFILE_ID),
        "empty remote-headless must not be listed: {empty_list:?}"
    );

    // Populated remote-headless dir -> listed as profile "Headless", and untouched on disk.
    let sentinel = legacy_dir.join("Local State");
    std::fs::write(&sentinel, b"{\"os_crypt\":{}}").unwrap();
    let with_data = backend.list_profiles().await;
    let headless_entry = with_data
        .iter()
        .find(|p| p.id == HEADLESS_PROFILE_ID)
        .expect("legacy remote-headless listed as Headless");
    assert_eq!(headless_entry.name, "Headless");
    assert!(headless_entry.is_legacy_headless);
    assert!(
        sentinel.is_file(),
        "legacy data must never be deleted or renamed"
    );
}

#[tokio::test]
async fn missing_engine_returns_typed_engine_not_installed_for_named_profile() {
    let root = tempfile::tempdir().unwrap();
    let engine = FakeEngine::with_readiness(Err(RemoteBrowserError::EngineNotInstalled {
        installable: true,
    }));
    let backend = HeadlessBrowserBackend::with_data_root(engine.clone(), root.path().to_path_buf());
    let err = backend
        .open_tab_in_profile(
            OpenHeadlessTabRequest {
                url: "https://example.com".into(),
                viewport: Some(DEFAULT_VIEWPORT),
                profile_id: Some("work".into()),
                tab_id: None,
                origin_engine: None,
                is_agent_tab: false,
            },
            None,
            BrowserSecurityContext::Remote,
        )
        .await
        .unwrap_err();
    assert_eq!(
        err,
        RemoteBrowserError::EngineNotInstalled { installable: true }
    );
    assert!(backend.owned_profile_ids().is_empty());
    let work_dir = crate::browser::data_paths::cef_profile_dir(root.path(), "work");
    assert!(
        !work_dir.exists(),
        "refused open must not create lock or dir"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn backend_reclaims_stale_lock_only_after_killed_owner_pid_is_dead() {
    let root = tempfile::tempdir().unwrap();
    let engine = FakeEngine::ready();
    let backend = HeadlessBrowserBackend::with_data_root(engine.clone(), root.path().to_path_buf());
    backend.set_app_seen_override(Some(AppSeenState::Aware));

    let work_dir = crate::browser::data_paths::cef_profile_dir(root.path(), "work");
    std::fs::create_dir_all(&work_dir).unwrap();

    // Spawn a real child standing in for a crashed desktop owner.
    let mut child = std::process::Command::new("sleep")
        .arg("60")
        .spawn()
        .expect("spawn sleep");
    let pid = child.id();
    let stale_record = ProfileOwnerLockRecord {
        owner: ProfileOwnerKind::Desktop,
        pid,
        engine_pid: Some(pid),
        owner_start_time: ferryx_foundation::util::process_start_time(pid),
        engine_start_time: ferryx_foundation::util::process_start_time(pid),
        acquired_at_ms: 1_700_000_000_000,
    };
    std::fs::write(
        crate::browser::profile_lock::profile_owner_lock_path(&work_dir),
        serde_json::to_string(&stale_record).unwrap(),
    )
    .unwrap();

    // While child PID is alive, daemon MUST refuse with ProfileInUse.
    let refused = backend
        .open_tab_in_profile(
            OpenHeadlessTabRequest {
                url: "https://example.com".into(),
                viewport: Some(DEFAULT_VIEWPORT),
                profile_id: Some("work".into()),
                tab_id: None,
                origin_engine: None,
                is_agent_tab: false,
            },
            None,
            BrowserSecurityContext::Remote,
        )
        .await;
    assert_eq!(
        refused,
        Err(RemoteBrowserError::ProfileInUse {
            profile_id: "work".into(),
            owner: "desktop".into(),
        })
    );

    // `kill -9` and reap the owner; now daemon proves the PID dead and reclaims the profile.
    assert_eq!(unsafe { libc::kill(pid as libc::pid_t, libc::SIGKILL) }, 0);
    let _ = child.wait();

    let opened = backend
        .open_tab_in_profile(
            OpenHeadlessTabRequest {
                url: "https://example.com".into(),
                viewport: Some(DEFAULT_VIEWPORT),
                profile_id: Some("work".into()),
                tab_id: None,
                origin_engine: None,
                is_agent_tab: false,
            },
            None,
            BrowserSecurityContext::Remote,
        )
        .await
        .expect("dead owner lock reclaimed cleanly");
    assert_eq!(opened.effective_profile_id, "work");
    assert_eq!(
        inspect_profile_lock(&work_dir).unwrap().unwrap().owner,
        ProfileOwnerKind::Daemon
    );
}
