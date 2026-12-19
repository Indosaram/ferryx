use crate::browser::BrowserError;
use crate::ipc::error::{IpcError, IpcErrorCode};
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
#[cfg(feature = "desktop")]
use tauri::AppHandle;
#[cfg(all(feature = "desktop", target_os = "macos"))]
use tauri::Manager;

#[cfg(target_os = "macos")]
use objc2::rc::Retained;
#[cfg(target_os = "macos")]
use objc2::{class, msg_send, runtime::AnyObject};
#[cfg(target_os = "macos")]
use objc2_foundation::NSString;

/// Maximum dimension on either edge for native snapshot capture.
pub const MAX_CAPTURE_EDGE: u32 = 2048;
/// Maximum pixel count for native snapshot capture (4 Megapixels).
pub const MAX_CAPTURE_PIXELS: u64 = 4_000_000;

/// Clamps or scales down snapshot dimensions so that neither edge exceeds `MAX_CAPTURE_EDGE`
/// and total pixels do not exceed `MAX_CAPTURE_PIXELS`, preserving aspect ratio.
pub fn clamp_capture_dimensions(width: u32, height: u32) -> (u32, u32) {
    if width == 0 || height == 0 {
        return (1, 1);
    }
    let mut w = width as f64;
    let mut h = height as f64;

    // First clamp edges to MAX_CAPTURE_EDGE while maintaining aspect ratio
    if w > MAX_CAPTURE_EDGE as f64 || h > MAX_CAPTURE_EDGE as f64 {
        let scale = (MAX_CAPTURE_EDGE as f64 / w).min(MAX_CAPTURE_EDGE as f64 / h);
        w *= scale;
        h *= scale;
    }

    // Next check total pixels <= MAX_CAPTURE_PIXELS
    let pixels = w * h;
    if pixels > MAX_CAPTURE_PIXELS as f64 {
        let scale = (MAX_CAPTURE_PIXELS as f64 / pixels).sqrt();
        w *= scale;
        h *= scale;
    }

    let mut clamped_w = (w.round() as u32).clamp(1, MAX_CAPTURE_EDGE);
    let mut clamped_h = (h.round() as u32).clamp(1, MAX_CAPTURE_EDGE);

    while (clamped_w as u64) * (clamped_h as u64) > MAX_CAPTURE_PIXELS {
        if clamped_w >= clamped_h && clamped_w > 1 {
            clamped_w -= 1;
        } else if clamped_h > 1 {
            clamped_h -= 1;
        } else {
            break;
        }
    }

    (clamped_w, clamped_h)
}

/// WKSnapshotConfiguration.snapshotWidth is in points, and WebKit renders the snapshot at
/// the window's backing scale. Returns the point width whose bitmap is `target_pixels`
/// wide, so a 2x display does not double the frame past the capture caps.
pub fn snapshot_width_points(target_pixels: u32, backing_scale: f64) -> f64 {
    let scale = if backing_scale.is_finite() && backing_scale >= 1.0 {
        backing_scale
    } else {
        1.0
    };
    target_pixels as f64 / scale
}

/// The target image encoding for browser snapshots.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SnapshotFormat {
    #[default]
    Png,
    Jpeg {
        quality: u8,
    },
}

/// Options controlling the snapshot capture.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SnapshotOptions {
    pub format: SnapshotFormat,
    pub max_width: Option<u32>,
    pub max_height: Option<u32>,
}

impl SnapshotOptions {
    pub fn png() -> Self {
        Self {
            format: SnapshotFormat::Png,
            max_width: None,
            max_height: None,
        }
    }

    pub fn jpeg(quality: u8) -> Self {
        Self {
            format: SnapshotFormat::Jpeg {
                quality: quality.min(100),
            },
            max_width: None,
            max_height: None,
        }
    }

    pub fn with_bounds(mut self, width: u32, height: u32) -> Self {
        let (w, h) = clamp_capture_dimensions(width, height);
        self.max_width = Some(w);
        self.max_height = Some(h);
        self
    }
}

impl Default for SnapshotOptions {
    fn default() -> Self {
        Self::png()
    }
}

/// An in-memory browser snapshot containing encoded image bytes and metadata.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BrowserSnapshot {
    pub bytes: Vec<u8>,
    pub format: SnapshotFormat,
    pub width: u32,
    pub height: u32,
}

impl BrowserSnapshot {
    pub fn new(bytes: Vec<u8>, format: SnapshotFormat, width: u32, height: u32) -> Self {
        Self {
            bytes,
            format,
            width,
            height,
        }
    }
}

/// Trait abstracting the memory snapshot capture of a browser webview.
pub trait BrowserSnapshotSource: Send + Sync {
    fn is_supported(&self) -> bool {
        true
    }

    fn supported_formats(&self) -> Vec<String> {
        if self.is_supported() {
            vec!["jpeg".into(), "png".into()]
        } else {
            vec![]
        }
    }

    fn capture_snapshot<'a>(
        &'a self,
        webview_label: &'a str,
        options: SnapshotOptions,
    ) -> Pin<Box<dyn Future<Output = Result<BrowserSnapshot, IpcError>> + Send + 'a>>;

    /// Waits, within the post-approval grace, for a hidden tab to come back on screen before the
    /// capture is issued. The approval card is a viewport occluder, so the frontend hides every
    /// browser pane while it is up; the requester hears the answer before the closing card shows
    /// the pane again, so a capture right after Approve can otherwise be refused `tab_hidden` on
    /// a tab the user just saw (todo 75; todo 69 waited only inside the CEF backend). Each source
    /// overrides this with its own tab identity and visibility signal; the default does nothing
    /// (a source that does not name its tab cannot tell a card-hidden tab from a shown one).
    /// Never a fixed sleep and never parked past the grace.
    fn wait_post_approval_reshow<'a>(
        &'a self,
    ) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>> {
        Box::pin(async move {})
    }

    fn take_snapshot<'a>(
        &'a self,
        webview_label: &'a str,
        options: SnapshotOptions,
    ) -> Pin<Box<dyn Future<Output = Result<BrowserSnapshot, IpcError>> + Send + 'a>> {
        Box::pin(async move {
            self.wait_post_approval_reshow().await;
            self.capture_snapshot(webview_label, options).await
        })
    }

    fn take_snapshot_coordinated<'a>(
        &'a self,
        webview_label: &'a str,
        options: SnapshotOptions,
        coordinator: SnapshotCallbackCoordinator,
    ) -> Pin<Box<dyn Future<Output = Result<BrowserSnapshot, IpcError>> + Send + 'a>> {
        Box::pin(async move {
            let result = self.take_snapshot(webview_label, options).await;
            coordinator.complete(result.clone());
            result
        })
    }
}

type SnapshotSender = tokio::sync::oneshot::Sender<Result<BrowserSnapshot, IpcError>>;
type PermitReleaser = Box<dyn FnOnce() + Send + 'static>;

/// Thread-safe coordinator for native snapshot callbacks.
///
/// Ensures:
/// - Single-use delivery: only the first callback delivers the result.
/// - Duplicate callback rejection: subsequent calls return false without panicking.
/// - Late arrival safety: if the receiver timed out or was dropped, completion returns false without panicking.
/// - Late callback quarantine: safely quarantine/discard late-arriving callbacks after timeout without leaking permits or corrupting state.
#[derive(Clone)]
pub struct SnapshotCallbackCoordinator {
    sender: Arc<Mutex<Option<SnapshotSender>>>,
    call_count: Arc<AtomicUsize>,
    timed_out: Arc<std::sync::atomic::AtomicBool>,
    quarantined: Arc<std::sync::atomic::AtomicBool>,
    late_arrivals: Arc<AtomicUsize>,
    permit_releaser: Arc<Mutex<Option<PermitReleaser>>>,
}

impl SnapshotCallbackCoordinator {
    pub fn new() -> (
        Self,
        tokio::sync::oneshot::Receiver<Result<BrowserSnapshot, IpcError>>,
    ) {
        let (tx, rx) = tokio::sync::oneshot::channel();
        (
            Self {
                sender: Arc::new(Mutex::new(Some(tx))),
                call_count: Arc::new(AtomicUsize::new(0)),
                timed_out: Arc::new(std::sync::atomic::AtomicBool::new(false)),
                quarantined: Arc::new(std::sync::atomic::AtomicBool::new(false)),
                late_arrivals: Arc::new(AtomicUsize::new(0)),
                permit_releaser: Arc::new(Mutex::new(None)),
            },
            rx,
        )
    }

    /// Attaches a fresh oneshot channel to this coordinator, returning the receiver.
    pub fn attach_channel(
        &self,
    ) -> tokio::sync::oneshot::Receiver<Result<BrowserSnapshot, IpcError>> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let mut guard = match self.sender.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        *guard = Some(tx);
        rx
    }

    /// Attaches an optional permit releaser that is guaranteed to run once on callback completion
    /// or late arrival discard, preventing permit leaks even if the operation timed out.
    pub fn set_permit_releaser<F: FnOnce() + Send + 'static>(&self, releaser: F) {
        let mut guard = match self.permit_releaser.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        *guard = Some(Box::new(releaser));
    }

    pub fn mark_timed_out(&self) {
        self.timed_out.store(true, Ordering::SeqCst);
        self.quarantined.store(true, Ordering::SeqCst);
    }

    pub fn is_timed_out(&self) -> bool {
        self.timed_out.load(Ordering::SeqCst)
    }

    pub fn is_quarantined(&self) -> bool {
        self.quarantined.load(Ordering::SeqCst)
    }

    pub fn late_arrivals(&self) -> usize {
        self.late_arrivals.load(Ordering::SeqCst)
    }

    fn release_permit(&self) {
        let mut guard = match self.permit_releaser.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        if let Some(releaser) = guard.take() {
            releaser();
        }
    }

    pub fn complete(&self, result: Result<BrowserSnapshot, IpcError>) -> bool {
        self.call_count.fetch_add(1, Ordering::SeqCst);

        // Always release permit regardless of whether delivery succeeds or is quarantined
        self.release_permit();

        if self.is_timed_out() {
            // Safely quarantine and discard late callback without leaking permits or corrupting state
            self.late_arrivals.fetch_add(1, Ordering::SeqCst);
            self.quarantined.store(false, Ordering::SeqCst);
            return false;
        }

        let mut guard = match self.sender.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        if let Some(tx) = guard.take() {
            if tx.send(result).is_ok() {
                true
            } else {
                // Receiver was dropped before completion (e.g. caller cancelled or timed out)
                self.late_arrivals.fetch_add(1, Ordering::SeqCst);
                false
            }
        } else {
            // Duplicate callback
            false
        }
    }

    pub fn call_count(&self) -> usize {
        self.call_count.load(Ordering::SeqCst)
    }
}

/// Waits for a snapshot completion on an async oneshot channel with a bounded timeout.
/// Replaces the per-request OS thread spawn from earlier implementations.
pub async fn await_snapshot_completion(
    rx: tokio::sync::oneshot::Receiver<Result<BrowserSnapshot, IpcError>>,
    timeout: Duration,
) -> Result<BrowserSnapshot, IpcError> {
    match tokio::time::timeout(timeout, rx).await {
        Ok(Ok(result)) => result,
        Ok(Err(_closed)) => Err(IpcError::new(
            IpcErrorCode::BrowserScreenshotFailed,
            "snapshot task channel closed",
        )),
        Err(_elapsed) => Err(IpcError::new(
            IpcErrorCode::BrowserScreenshotFailed,
            format!("screenshot timed out after {}ms", timeout.as_millis()),
        )),
    }
}

pub async fn await_coordinator_completion(
    coordinator: &SnapshotCallbackCoordinator,
    rx: tokio::sync::oneshot::Receiver<Result<BrowserSnapshot, IpcError>>,
    timeout: Duration,
) -> Result<BrowserSnapshot, IpcError> {
    match tokio::time::timeout(timeout, rx).await {
        Ok(Ok(result)) => result,
        Ok(Err(_closed)) => Err(IpcError::new(
            IpcErrorCode::BrowserScreenshotFailed,
            "snapshot task channel closed",
        )),
        Err(_elapsed) => {
            coordinator.mark_timed_out();
            Err(IpcError::new(
                IpcErrorCode::BrowserScreenshotFailed,
                format!("screenshot timed out after {}ms", timeout.as_millis()),
            ))
        }
    }
}

#[cfg(feature = "desktop")]
/// Production snapshot source backed by Tauri's AppHandle and webviews.
pub struct TauriBrowserSnapshotSource<R: tauri::Runtime> {
    #[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
    app: AppHandle<R>,
    #[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
    _app: AppHandle<R>,
    #[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
    timeout: Duration,
    /// The tab's manager record and identity, for the post-approval reshow grace: a webview tab
    /// the approval card hid waits on the manager's visibility signal (todo 75). `None` on paths
    /// that cannot name the tab (the wait is then a no-op and a hidden tab is refused as before).
    reshow: Option<ReshowTab>,
}

#[cfg(feature = "desktop")]
#[derive(Clone)]
struct ReshowTab {
    manager: Arc<crate::browser::BrowserManager>,
    browser_id: String,
}

#[cfg(feature = "desktop")]
impl<R: tauri::Runtime> TauriBrowserSnapshotSource<R> {
    pub fn new(app: AppHandle<R>) -> Self {
        Self::with_timeout(app, Duration::from_secs(10))
    }

    pub fn with_timeout(app: AppHandle<R>, timeout: Duration) -> Self {
        #[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
        {
            Self {
                app,
                timeout,
                reshow: None,
            }
        }
        #[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
        {
            let _ = timeout;
            Self {
                _app: app,
                reshow: None,
            }
        }
    }

    /// Names the tab for the post-approval reshow grace, so a hidden webview tab waits on the
    /// manager's visibility signal before its capture is issued (todo 75).
    pub fn with_reshow_tab(
        mut self,
        manager: Arc<crate::browser::BrowserManager>,
        browser_id: &str,
    ) -> Self {
        self.reshow = Some(ReshowTab {
            manager,
            browser_id: browser_id.to_string(),
        });
        self
    }

    #[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
    fn wait_for_reshow(&self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        Box::pin(async move {
            let Some(tab) = &self.reshow else {
                return;
            };
            let Some(left) = crate::browser::agent::service::approval_reshow_left(
                std::time::Instant::now(),
            ) else {
                return;
            };
            let deadline = tokio::time::Instant::now() + left;
            let signal = crate::browser::manager::browser_visibility_changed();
            loop {
                // Subscribe before reading, so a show between the read and the wait is not lost.
                let changed = signal.notified();
                tokio::pin!(changed);
                changed.as_mut().enable();
                if !tab.manager.is_hidden(&tab.browser_id) {
                    return;
                }
                if tokio::time::timeout_at(deadline, changed).await.is_err() {
                    return;
                }
            }
        })
    }
}

#[cfg(feature = "desktop")]
#[cfg(target_os = "macos")]
impl<R: tauri::Runtime> BrowserSnapshotSource for TauriBrowserSnapshotSource<R> {
    fn wait_post_approval_reshow<'a>(&'a self) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>> {
        self.wait_for_reshow()
    }

    fn capture_snapshot<'a>(
        &'a self,
        webview_label: &'a str,
        options: SnapshotOptions,
    ) -> Pin<Box<dyn Future<Output = Result<BrowserSnapshot, IpcError>> + Send + 'a>> {
        Box::pin(async move {
            capture_webview_snapshot(&self.app, webview_label, options, self.timeout).await
        })
    }

    fn take_snapshot_coordinated<'a>(
        &'a self,
        webview_label: &'a str,
        options: SnapshotOptions,
        coordinator: SnapshotCallbackCoordinator,
    ) -> Pin<Box<dyn Future<Output = Result<BrowserSnapshot, IpcError>> + Send + 'a>> {
        Box::pin(async move {
            capture_webview_snapshot_with_coordinator(
                &self.app,
                webview_label,
                options,
                self.timeout,
                Some(coordinator),
            )
            .await
        })
    }
}

#[cfg(feature = "desktop")]
#[cfg(target_os = "windows")]
impl<R: tauri::Runtime> BrowserSnapshotSource for TauriBrowserSnapshotSource<R> {
    fn wait_post_approval_reshow<'a>(&'a self) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>> {
        self.wait_for_reshow()
    }

    fn capture_snapshot<'a>(
        &'a self,
        webview_label: &'a str,
        options: SnapshotOptions,
    ) -> Pin<Box<dyn Future<Output = Result<BrowserSnapshot, IpcError>> + Send + 'a>> {
        Box::pin(async move {
            crate::browser::agent::platform::windows::capture_webview_snapshot(
                &self.app,
                webview_label,
                options,
                self.timeout,
            )
            .await
        })
    }

    fn take_snapshot_coordinated<'a>(
        &'a self,
        webview_label: &'a str,
        options: SnapshotOptions,
        coordinator: SnapshotCallbackCoordinator,
    ) -> Pin<Box<dyn Future<Output = Result<BrowserSnapshot, IpcError>> + Send + 'a>> {
        Box::pin(async move {
            crate::browser::agent::platform::windows::capture_webview_snapshot_with_coordinator(
                &self.app,
                webview_label,
                options,
                self.timeout,
                Some(coordinator),
            )
            .await
        })
    }
}

#[cfg(feature = "desktop")]
#[cfg(target_os = "linux")]
impl<R: tauri::Runtime> BrowserSnapshotSource for TauriBrowserSnapshotSource<R> {
    fn wait_post_approval_reshow<'a>(&'a self) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>> {
        self.wait_for_reshow()
    }

    fn capture_snapshot<'a>(
        &'a self,
        webview_label: &'a str,
        options: SnapshotOptions,
    ) -> Pin<Box<dyn Future<Output = Result<BrowserSnapshot, IpcError>> + Send + 'a>> {
        Box::pin(async move {
            crate::browser::agent::platform::linux::capture_webview_snapshot(
                &self.app,
                webview_label,
                options,
                self.timeout,
            )
            .await
        })
    }

    fn take_snapshot_coordinated<'a>(
        &'a self,
        webview_label: &'a str,
        options: SnapshotOptions,
        coordinator: SnapshotCallbackCoordinator,
    ) -> Pin<Box<dyn Future<Output = Result<BrowserSnapshot, IpcError>> + Send + 'a>> {
        Box::pin(async move {
            crate::browser::agent::platform::linux::capture_webview_snapshot_with_coordinator(
                &self.app,
                webview_label,
                options,
                self.timeout,
                Some(coordinator),
            )
            .await
        })
    }
}

#[cfg(feature = "desktop")]
#[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
impl<R: tauri::Runtime> BrowserSnapshotSource for TauriBrowserSnapshotSource<R> {
    fn is_supported(&self) -> bool {
        false
    }

    fn supported_formats(&self) -> Vec<String> {
        vec![]
    }

    fn capture_snapshot<'a>(
        &'a self,
        _webview_label: &'a str,
        _options: SnapshotOptions,
    ) -> Pin<Box<dyn Future<Output = Result<BrowserSnapshot, IpcError>> + Send + 'a>> {
        Box::pin(async move {
            Err(IpcError::new(
                IpcErrorCode::Unsupported,
                "screenshots are unavailable on this platform: native webview capture supports macOS, Windows and Linux only",
            ))
        })
    }
}

#[cfg(feature = "desktop")]
/// Standalone capture helper delegating to `TauriBrowserSnapshotSource`.
pub async fn capture_browser_snapshot<R: tauri::Runtime>(
    app: &AppHandle<R>,
    webview_label: &str,
    options: SnapshotOptions,
) -> Result<BrowserSnapshot, IpcError> {
    TauriBrowserSnapshotSource::new(app.clone())
        .capture_snapshot(webview_label, options)
        .await
}

#[cfg(feature = "desktop")]
#[cfg(target_os = "macos")]
pub async fn capture_webview_snapshot<R: tauri::Runtime>(
    app: &AppHandle<R>,
    webview_label: &str,
    options: SnapshotOptions,
    timeout: Duration,
) -> Result<BrowserSnapshot, IpcError> {
    capture_webview_snapshot_with_coordinator(app, webview_label, options, timeout, None).await
}

#[cfg(feature = "desktop")]
#[cfg(target_os = "macos")]
pub async fn capture_webview_snapshot_with_coordinator<R: tauri::Runtime>(
    app: &AppHandle<R>,
    webview_label: &str,
    options: SnapshotOptions,
    timeout: Duration,
    coordinator_opt: Option<SnapshotCallbackCoordinator>,
) -> Result<BrowserSnapshot, IpcError> {
    let webview = app
        .get_webview(webview_label)
        .ok_or_else(|| BrowserError::WebviewNotFound(webview_label.to_string()))?;

    let (coordinator, rx) = match coordinator_opt {
        Some(c) => {
            let rx = c.attach_channel();
            (c, rx)
        }
        None => SnapshotCallbackCoordinator::new(),
    };
    let coordinator_clone = coordinator.clone();

    webview
        .with_webview(move |platform| unsafe {
            let view: &AnyObject = &*platform.inner().cast();
            let coordinator = coordinator;
            let callback =
                block2::RcBlock::new(move |image: *mut AnyObject, error: *mut AnyObject| {
                    let result = parse_native_snapshot_result(image, error, options);
                    let _ = coordinator.complete(result);
                });

            // Enforce MAX_CAPTURE_EDGE and MAX_CAPTURE_PIXELS before native capture
            let (target_w, _target_h) = match (options.max_width, options.max_height) {
                (Some(w), Some(h)) => {
                    let (cw, ch) = clamp_capture_dimensions(w, h);
                    (Some(cw), Some(ch))
                }
                (Some(w), None) => (Some(w.min(MAX_CAPTURE_EDGE)), None),
                (None, Some(h)) => (None, Some(h.min(MAX_CAPTURE_EDGE))),
                (None, None) => (None, None),
            };

            let config: Option<Retained<AnyObject>> = if let Some(tw) = target_w {
                let window: Option<Retained<AnyObject>> = msg_send![view, window];
                let backing_scale: f64 = match window.as_deref() {
                    Some(window) => msg_send![window, backingScaleFactor],
                    None => 1.0,
                };
                let conf: Retained<AnyObject> = msg_send![class!(WKSnapshotConfiguration), new];
                let width_num: Retained<AnyObject> = msg_send![
                    class!(NSNumber),
                    numberWithDouble: snapshot_width_points(tw, backing_scale)
                ];
                let _: () = msg_send![&*conf, setSnapshotWidth: &*width_num];
                Some(conf)
            } else {
                None
            };
            let config_ptr = config
                .as_ref()
                .map(|c| &**c as *const AnyObject)
                .unwrap_or(std::ptr::null());

            let _: () = msg_send![
                view,
                takeSnapshotWithConfiguration: config_ptr,
                completionHandler: &*callback
            ];
        })
        .map_err(|e| {
            IpcError::new(
                IpcErrorCode::BrowserScreenshotFailed,
                format!("failed to attach webview snapshot handler: {e}"),
            )
        })?;

    await_coordinator_completion(&coordinator_clone, rx, timeout).await
}

/// Parses the AppKit / WebKit snapshot completion objects strictly on the main thread.
/// Objective-C objects never leave this function; only Rust `Vec<u8>` is returned.
///
/// # Safety
/// Call on the AppKit main thread. Non-null `image` and `error` pointers must name
/// live NSImage and NSError objects, respectively, for the duration of this call.
#[cfg(target_os = "macos")]
pub unsafe fn parse_native_snapshot_result(
    image: *mut AnyObject,
    error: *mut AnyObject,
    options: SnapshotOptions,
) -> Result<BrowserSnapshot, IpcError> {
    if !error.is_null() || image.is_null() {
        return Err(IpcError::new(
            IpcErrorCode::BrowserScreenshotFailed,
            "WKWebView snapshot failed",
        ));
    }

    let tiff: Option<Retained<AnyObject>> = msg_send![image, TIFFRepresentation];
    let tiff = tiff.ok_or_else(|| {
        IpcError::new(
            IpcErrorCode::BrowserScreenshotFailed,
            "snapshot has no TIFF representation",
        )
    })?;

    let bitmap: Option<Retained<AnyObject>> =
        msg_send![class!(NSBitmapImageRep), imageRepWithData: &*tiff];
    let bitmap = bitmap.ok_or_else(|| {
        IpcError::new(
            IpcErrorCode::BrowserScreenshotFailed,
            "cannot decode snapshot bitmap image",
        )
    })?;

    let pixels_wide: isize = msg_send![&*bitmap, pixelsWide];
    let pixels_high: isize = msg_send![&*bitmap, pixelsHigh];
    let (width, height) = if pixels_wide > 0 && pixels_high > 0 {
        (pixels_wide as u32, pixels_high as u32)
    } else {
        let size: objc2_foundation::NSSize = msg_send![image, size];
        (size.width.max(1.0) as u32, size.height.max(1.0) as u32)
    };

    let (type_code, properties) = match options.format {
        SnapshotFormat::Png => {
            let props: Retained<AnyObject> = msg_send![class!(NSDictionary), dictionary];
            (4usize, props) // NSBitmapImageFileTypePNG
        }
        SnapshotFormat::Jpeg { quality } => {
            let factor = (quality.min(100) as f32) / 100.0;
            let factor_num: Option<Retained<AnyObject>> =
                msg_send![class!(NSNumber), numberWithFloat: factor];
            let key = NSString::from_str("NSImageCompressionFactor");
            let props: Option<Retained<AnyObject>> = if let Some(num) = factor_num {
                msg_send![class!(NSDictionary), dictionaryWithObject: &*num, forKey: &*key]
            } else {
                None
            };
            let props = props.unwrap_or_else(|| msg_send![class!(NSDictionary), dictionary]);
            (3usize, props) // NSBitmapImageFileTypeJPEG
        }
    };

    let data: Option<Retained<AnyObject>> = msg_send![
        &*bitmap,
        representationUsingType: type_code,
        properties: &*properties
    ];
    let data = data.ok_or_else(|| {
        IpcError::new(
            IpcErrorCode::BrowserScreenshotFailed,
            match options.format {
                SnapshotFormat::Png => "cannot encode snapshot to PNG",
                SnapshotFormat::Jpeg { .. } => "cannot encode snapshot to JPEG",
            },
        )
    })?;

    let length: usize = msg_send![&*data, length];
    if length == 0 {
        return Err(IpcError::new(
            IpcErrorCode::BrowserScreenshotFailed,
            "empty snapshot generated",
        ));
    }

    let pointer: *const u8 = msg_send![&*data, bytes];
    let bytes = std::slice::from_raw_parts(pointer, length).to_vec();

    Ok(BrowserSnapshot::new(bytes, options.format, width, height))
}

/// Standalone snapshot source that always returns typed `Unsupported`.
pub struct UnsupportedSnapshotSource;

impl BrowserSnapshotSource for UnsupportedSnapshotSource {
    fn is_supported(&self) -> bool {
        false
    }

    fn supported_formats(&self) -> Vec<String> {
        vec![]
    }

    fn capture_snapshot<'a>(
        &'a self,
        _webview_label: &'a str,
        _options: SnapshotOptions,
    ) -> Pin<Box<dyn Future<Output = Result<BrowserSnapshot, IpcError>> + Send + 'a>> {
        Box::pin(async move {
            Err(IpcError::new(
                IpcErrorCode::Unsupported,
                "screenshots are unavailable on this platform: native webview capture supports macOS, Windows and Linux only",
            ))
        })
    }
}

/// Injectable fake snapshot behaviors for unit and integration tests.
#[derive(Debug, Clone)]
pub enum FakeSnapshotBehavior {
    Fixed(BrowserSnapshot),
    Auto {
        width: u32,
        height: u32,
    },
    WebviewNotFound,
    NativeError(String),
    NullImage,
    BitmapDecodeError,
    EncodeError,
    EmptyImageData,
    Timeout,
    Delayed {
        delay: Duration,
        result: Result<BrowserSnapshot, IpcError>,
    },
    Duplicate {
        first: Result<BrowserSnapshot, IpcError>,
        second: Result<BrowserSnapshot, IpcError>,
    },
    Unsupported,
    Error(IpcError),
}

/// Injectable fake snapshot source for deterministic unit testing.
pub struct FakeBrowserSnapshotSource {
    behaviors: Mutex<std::collections::HashMap<String, FakeSnapshotBehavior>>,
    default_behavior: Mutex<FakeSnapshotBehavior>,
    timeout: Duration,
    call_count: Arc<AtomicUsize>,
    last_requested_format: Mutex<Option<SnapshotFormat>>,
}

impl FakeBrowserSnapshotSource {
    pub fn new(default_behavior: FakeSnapshotBehavior) -> Self {
        Self {
            behaviors: Mutex::new(std::collections::HashMap::new()),
            default_behavior: Mutex::new(default_behavior),
            timeout: Duration::from_millis(50),
            call_count: Arc::new(AtomicUsize::new(0)),
            last_requested_format: Mutex::new(None),
        }
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    pub fn set_behavior(&self, webview_label: &str, behavior: FakeSnapshotBehavior) {
        self.behaviors
            .lock()
            .unwrap()
            .insert(webview_label.to_string(), behavior);
    }

    pub fn call_count(&self) -> usize {
        self.call_count.load(Ordering::SeqCst)
    }

    pub fn last_format(&self) -> Option<SnapshotFormat> {
        *self.last_requested_format.lock().unwrap()
    }
}

impl BrowserSnapshotSource for FakeBrowserSnapshotSource {
    fn is_supported(&self) -> bool {
        !matches!(
            *self.default_behavior.lock().unwrap(),
            FakeSnapshotBehavior::Unsupported
        )
    }

    fn supported_formats(&self) -> Vec<String> {
        if self.is_supported() {
            vec!["jpeg".into(), "png".into()]
        } else {
            vec![]
        }
    }

    fn capture_snapshot<'a>(
        &'a self,
        webview_label: &'a str,
        options: SnapshotOptions,
    ) -> Pin<Box<dyn Future<Output = Result<BrowserSnapshot, IpcError>> + Send + 'a>> {
        self.call_count.fetch_add(1, Ordering::SeqCst);
        *self.last_requested_format.lock().unwrap() = Some(options.format);

        let behavior = self
            .behaviors
            .lock()
            .unwrap()
            .get(webview_label)
            .cloned()
            .unwrap_or_else(|| self.default_behavior.lock().unwrap().clone());

        let timeout = self.timeout;
        let label = webview_label.to_string();

        Box::pin(async move {
            match behavior {
                FakeSnapshotBehavior::Fixed(snapshot) => Ok(snapshot),
                FakeSnapshotBehavior::Auto { width, height } => {
                    let (w, h) = match (options.max_width, options.max_height) {
                        (Some(tw), Some(th)) => clamp_capture_dimensions(tw, th),
                        (Some(tw), None) => clamp_capture_dimensions(tw, height),
                        (None, Some(th)) => clamp_capture_dimensions(width, th),
                        (None, None) => clamp_capture_dimensions(width, height),
                    };
                    let bytes = match options.format {
                        SnapshotFormat::Png => sample_valid_png_bytes(),
                        SnapshotFormat::Jpeg { .. } => sample_valid_jpeg_bytes(),
                    };
                    Ok(BrowserSnapshot::new(bytes, options.format, w, h))
                }
                FakeSnapshotBehavior::WebviewNotFound => {
                    Err(BrowserError::WebviewNotFound(label).into())
                }
                FakeSnapshotBehavior::NativeError(msg) => Err(IpcError::new(
                    IpcErrorCode::BrowserScreenshotFailed,
                    format!("WKWebView snapshot failed: {msg}"),
                )),
                FakeSnapshotBehavior::NullImage => Err(IpcError::new(
                    IpcErrorCode::BrowserScreenshotFailed,
                    "WKWebView snapshot failed: null image",
                )),
                FakeSnapshotBehavior::BitmapDecodeError => Err(IpcError::new(
                    IpcErrorCode::BrowserScreenshotFailed,
                    "cannot decode snapshot bitmap image",
                )),
                FakeSnapshotBehavior::EncodeError => Err(IpcError::new(
                    IpcErrorCode::BrowserScreenshotFailed,
                    match options.format {
                        SnapshotFormat::Png => "cannot encode snapshot to PNG",
                        SnapshotFormat::Jpeg { .. } => "cannot encode snapshot to JPEG",
                    },
                )),
                FakeSnapshotBehavior::EmptyImageData => Err(IpcError::new(
                    IpcErrorCode::BrowserScreenshotFailed,
                    "empty snapshot generated",
                )),
                FakeSnapshotBehavior::Timeout => {
                    let (coordinator, rx) = SnapshotCallbackCoordinator::new();
                    await_coordinator_completion(&coordinator, rx, timeout).await
                }
                FakeSnapshotBehavior::Delayed { delay, result } => {
                    let (coordinator, rx) = SnapshotCallbackCoordinator::new();
                    let coord_clone = coordinator.clone();
                    tokio::spawn(async move {
                        tokio::time::sleep(delay).await;
                        let _ = coord_clone.complete(result);
                    });
                    await_coordinator_completion(&coordinator, rx, timeout).await
                }
                FakeSnapshotBehavior::Duplicate { first, second } => {
                    let (coordinator, rx) = SnapshotCallbackCoordinator::new();
                    let _ = coordinator.complete(first);
                    let _ = coordinator.complete(second);
                    await_snapshot_completion(rx, timeout).await
                }
                FakeSnapshotBehavior::Unsupported => Err(IpcError::new(
                    IpcErrorCode::Unsupported,
                    "screenshots are unavailable on this platform",
                )),
                FakeSnapshotBehavior::Error(err) => Err(err),
            }
        })
    }

    fn take_snapshot_coordinated<'a>(
        &'a self,
        webview_label: &'a str,
        options: SnapshotOptions,
        coordinator: SnapshotCallbackCoordinator,
    ) -> Pin<Box<dyn Future<Output = Result<BrowserSnapshot, IpcError>> + Send + 'a>> {
        self.call_count.fetch_add(1, Ordering::SeqCst);
        *self.last_requested_format.lock().unwrap() = Some(options.format);

        let behavior = self
            .behaviors
            .lock()
            .unwrap()
            .get(webview_label)
            .cloned()
            .unwrap_or_else(|| self.default_behavior.lock().unwrap().clone());

        let timeout = self.timeout;
        let label = webview_label.to_string();

        Box::pin(async move {
            match behavior {
                FakeSnapshotBehavior::Timeout => {
                    let rx = coordinator.attach_channel();
                    await_coordinator_completion(&coordinator, rx, timeout).await
                }
                FakeSnapshotBehavior::Delayed { delay, result } => {
                    let rx = coordinator.attach_channel();
                    let coord_clone = coordinator.clone();
                    tokio::spawn(async move {
                        tokio::time::sleep(delay).await;
                        let _ = coord_clone.complete(result);
                    });
                    await_coordinator_completion(&coordinator, rx, timeout).await
                }
                FakeSnapshotBehavior::Fixed(snapshot) => {
                    let _ = coordinator.complete(Ok(snapshot.clone()));
                    Ok(snapshot)
                }
                FakeSnapshotBehavior::Auto { width, height } => {
                    let (w, h) = match (options.max_width, options.max_height) {
                        (Some(tw), Some(th)) => clamp_capture_dimensions(tw, th),
                        (Some(tw), None) => clamp_capture_dimensions(tw, height),
                        (None, Some(th)) => clamp_capture_dimensions(width, th),
                        (None, None) => clamp_capture_dimensions(width, height),
                    };
                    let bytes = match options.format {
                        SnapshotFormat::Png => sample_valid_png_bytes(),
                        SnapshotFormat::Jpeg { .. } => sample_valid_jpeg_bytes(),
                    };
                    let snap = BrowserSnapshot::new(bytes, options.format, w, h);
                    let _ = coordinator.complete(Ok(snap.clone()));
                    Ok(snap)
                }
                FakeSnapshotBehavior::WebviewNotFound => {
                    let err = BrowserError::WebviewNotFound(label).into();
                    let _ = coordinator.complete(Err(err));
                    Err(BrowserError::WebviewNotFound(webview_label.to_string()).into())
                }
                FakeSnapshotBehavior::NativeError(msg) => {
                    let err = IpcError::new(
                        IpcErrorCode::BrowserScreenshotFailed,
                        format!("WKWebView snapshot failed: {msg}"),
                    );
                    let _ = coordinator.complete(Err(err.clone()));
                    Err(err)
                }
                FakeSnapshotBehavior::NullImage => {
                    let err = IpcError::new(
                        IpcErrorCode::BrowserScreenshotFailed,
                        "WKWebView snapshot failed: null image",
                    );
                    let _ = coordinator.complete(Err(err.clone()));
                    Err(err)
                }
                FakeSnapshotBehavior::BitmapDecodeError => {
                    let err = IpcError::new(
                        IpcErrorCode::BrowserScreenshotFailed,
                        "cannot decode snapshot bitmap image",
                    );
                    let _ = coordinator.complete(Err(err.clone()));
                    Err(err)
                }
                FakeSnapshotBehavior::EncodeError => {
                    let err = IpcError::new(
                        IpcErrorCode::BrowserScreenshotFailed,
                        match options.format {
                            SnapshotFormat::Png => "cannot encode snapshot to PNG",
                            SnapshotFormat::Jpeg { .. } => "cannot encode snapshot to JPEG",
                        },
                    );
                    let _ = coordinator.complete(Err(err.clone()));
                    Err(err)
                }
                FakeSnapshotBehavior::EmptyImageData => {
                    let err = IpcError::new(
                        IpcErrorCode::BrowserScreenshotFailed,
                        "empty snapshot generated",
                    );
                    let _ = coordinator.complete(Err(err.clone()));
                    Err(err)
                }
                FakeSnapshotBehavior::Duplicate { first, second } => {
                    let rx = coordinator.attach_channel();
                    let _ = coordinator.complete(first);
                    let _ = coordinator.complete(second);
                    await_snapshot_completion(rx, timeout).await
                }
                FakeSnapshotBehavior::Unsupported => {
                    let err = IpcError::new(
                        IpcErrorCode::Unsupported,
                        "screenshots are unavailable on this platform",
                    );
                    let _ = coordinator.complete(Err(err.clone()));
                    Err(err)
                }
                FakeSnapshotBehavior::Error(err) => {
                    let _ = coordinator.complete(Err(err.clone()));
                    Err(err)
                }
            }
        })
    }
}

pub fn sample_valid_png_bytes() -> Vec<u8> {
    vec![
        0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1f,
        0x15, 0xc4, 0x89, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9c, 0x63, 0xf8,
        0xcf, 0xc0, 0x00, 0x00, 0x03, 0x01, 0x01, 0x00, 0x18, 0xdd, 0x8d, 0xb0, 0x00, 0x00, 0x00,
        0x00, 0x49, 0x45, 0x4e, 0x44, 0xae, 0x42, 0x60, 0x82,
    ]
}

pub fn sample_valid_jpeg_bytes() -> Vec<u8> {
    vec![
        0xff, 0xd8, 0xff, 0xe0, 0x00, 0x10, 0x4a, 0x46, 0x49, 0x46, 0x00, 0x01, 0x01, 0x00, 0x00,
        0x01, 0x00, 0x01, 0x00, 0x00, 0xff, 0xdb, 0x00, 0x43, 0x00, 0x08, 0x06, 0x06, 0x07, 0x06,
        0x05, 0x08, 0x07, 0x07, 0x07, 0x09, 0x09, 0x08, 0x0a, 0x0c, 0x14, 0x0d, 0x0c, 0x0b, 0x0b,
        0x0c, 0x19, 0x12, 0x13, 0x0f, 0x14, 0x1d, 0x1a, 0x1f, 0x1e, 0x1d, 0x1a, 0x1c, 0x1c, 0x20,
        0x24, 0x2e, 0x27, 0x20, 0x22, 0x2c, 0x23, 0x1c, 0x1c, 0x28, 0x37, 0x29, 0x2c, 0x30, 0x31,
        0x34, 0x34, 0x34, 0x1f, 0x27, 0x39, 0x3d, 0x38, 0x32, 0x3c, 0x2e, 0x33, 0x34, 0x32, 0xff,
        0xc0, 0x00, 0x0b, 0x08, 0x00, 0x01, 0x00, 0x01, 0x01, 0x01, 0x11, 0x00, 0xff, 0xc4, 0x00,
        0x14, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x09, 0xff, 0xda, 0x00, 0x08, 0x01, 0x01, 0x00, 0x00, 0x3f, 0x00, 0x37,
        0xff, 0xd9,
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_snapshot_png_success() {
        let source = FakeBrowserSnapshotSource::new(FakeSnapshotBehavior::Auto {
            width: 100,
            height: 80,
        });
        let snapshot = source
            .capture_snapshot("main-view", SnapshotOptions::png())
            .await
            .expect("PNG capture should succeed");
        assert_eq!(snapshot.format, SnapshotFormat::Png);
        assert_eq!(snapshot.width, 100);
        assert_eq!(snapshot.height, 80);
        assert!(snapshot.bytes.starts_with(&[0x89, b'P', b'N', b'G']));
    }

    #[tokio::test]
    async fn test_snapshot_jpeg_success() {
        let source = FakeBrowserSnapshotSource::new(FakeSnapshotBehavior::Auto {
            width: 640,
            height: 480,
        });
        let snapshot = source
            .capture_snapshot("main-view", SnapshotOptions::jpeg(75))
            .await
            .expect("JPEG capture should succeed");
        assert_eq!(snapshot.format, SnapshotFormat::Jpeg { quality: 75 });
        assert_eq!(snapshot.width, 640);
        assert_eq!(snapshot.height, 480);
        assert!(snapshot.bytes.starts_with(&[0xff, 0xd8]));
    }

    #[tokio::test]
    async fn test_snapshot_webview_missing() {
        let source = FakeBrowserSnapshotSource::new(FakeSnapshotBehavior::WebviewNotFound);
        let err = source
            .capture_snapshot("nonexistent-view", SnapshotOptions::png())
            .await
            .expect_err("Should fail when webview is missing");
        assert_eq!(err.code, IpcErrorCode::WebviewNotFound);
        assert!(err.message.contains("nonexistent-view"));
    }

    #[tokio::test]
    async fn test_snapshot_native_error() {
        let source = FakeBrowserSnapshotSource::new(FakeSnapshotBehavior::NativeError(
            "internal WebKit rendering error".into(),
        ));
        let err = source
            .capture_snapshot("main-view", SnapshotOptions::png())
            .await
            .expect_err("Should fail on native error");
        assert_eq!(err.code, IpcErrorCode::BrowserScreenshotFailed);
        assert!(err.message.contains("WKWebView snapshot failed"));
    }

    #[tokio::test]
    async fn test_snapshot_null_image() {
        let source = FakeBrowserSnapshotSource::new(FakeSnapshotBehavior::NullImage);
        let err = source
            .capture_snapshot("main-view", SnapshotOptions::png())
            .await
            .expect_err("Should fail on null image");
        assert_eq!(err.code, IpcErrorCode::BrowserScreenshotFailed);
        assert!(err.message.contains("null image"));
    }

    #[tokio::test]
    async fn test_snapshot_bitmap_failure() {
        let source = FakeBrowserSnapshotSource::new(FakeSnapshotBehavior::BitmapDecodeError);
        let err = source
            .capture_snapshot("main-view", SnapshotOptions::png())
            .await
            .expect_err("Should fail on bitmap decode error");
        assert_eq!(err.code, IpcErrorCode::BrowserScreenshotFailed);
        assert!(err.message.contains("bitmap"));
    }

    #[tokio::test]
    async fn test_snapshot_encode_failure() {
        let source = FakeBrowserSnapshotSource::new(FakeSnapshotBehavior::EncodeError);
        let err = source
            .capture_snapshot("main-view", SnapshotOptions::png())
            .await
            .expect_err("Should fail on encode error");
        assert_eq!(err.code, IpcErrorCode::BrowserScreenshotFailed);
        assert!(err.message.contains("encode"));
    }

    #[tokio::test]
    async fn test_snapshot_callback_timeout_no_callback() {
        let source = FakeBrowserSnapshotSource::new(FakeSnapshotBehavior::Timeout)
            .with_timeout(Duration::from_millis(30));
        let err = source
            .capture_snapshot("main-view", SnapshotOptions::png())
            .await
            .expect_err("Should fail on timeout when no callback arrives");
        assert_eq!(err.code, IpcErrorCode::BrowserScreenshotFailed);
        assert!(err.message.contains("timed out"));
    }

    #[tokio::test]
    async fn test_snapshot_duplicate_callback() {
        let ok_snap = BrowserSnapshot::new(sample_valid_png_bytes(), SnapshotFormat::Png, 10, 10);
        let dup_snap = BrowserSnapshot::new(vec![1, 2, 3], SnapshotFormat::Png, 20, 20);
        let source = FakeBrowserSnapshotSource::new(FakeSnapshotBehavior::Duplicate {
            first: Ok(ok_snap),
            second: Ok(dup_snap),
        });
        let res = source
            .capture_snapshot("main-view", SnapshotOptions::png())
            .await
            .expect("First callback should be delivered successfully");
        assert_eq!(res.width, 10);
        assert_eq!(res.height, 10);
    }

    #[tokio::test]
    async fn test_snapshot_late_arrival_after_timeout() {
        let ok_snap = BrowserSnapshot::new(sample_valid_png_bytes(), SnapshotFormat::Png, 10, 10);
        let source = FakeBrowserSnapshotSource::new(FakeSnapshotBehavior::Delayed {
            delay: Duration::from_millis(80),
            result: Ok(ok_snap),
        })
        .with_timeout(Duration::from_millis(20));

        let err = source
            .capture_snapshot("main-view", SnapshotOptions::png())
            .await
            .expect_err("Should time out before delayed callback arrives");
        assert_eq!(err.code, IpcErrorCode::BrowserScreenshotFailed);
        assert!(err.message.contains("timed out"));

        // Wait for late callback to complete in background without panic
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    #[tokio::test]
    async fn test_snapshot_close_after_callback() {
        let (coordinator, rx) = SnapshotCallbackCoordinator::new();
        // Drop receiver before callback completes
        drop(rx);
        // Coordinator completion should return false (channel closed) and NOT panic
        let completed = coordinator.complete(Ok(BrowserSnapshot::new(
            sample_valid_png_bytes(),
            SnapshotFormat::Png,
            1,
            1,
        )));
        assert!(!completed, "Should detect receiver was closed");
    }

    #[tokio::test]
    async fn test_snapshot_platform_unsupported() {
        let source = UnsupportedSnapshotSource;
        let err = source
            .capture_snapshot("main-view", SnapshotOptions::png())
            .await
            .expect_err("Should fail on unsupported platform");
        assert_eq!(err.code, IpcErrorCode::Unsupported);
        assert!(err.message.contains("unavailable on this platform"));
    }

    #[tokio::test]
    async fn test_unsupported_capability_matches_capture_error_contract() {
        // The platform stub: a source that reports itself unsupported must
        // advertise no formats and fail capture with a typed Unsupported error.
        let stub = UnsupportedSnapshotSource;
        assert!(!stub.is_supported());
        assert!(stub.supported_formats().is_empty());
        let stub_error = stub
            .capture_snapshot("main-view", SnapshotOptions::png())
            .await
            .expect_err("Unsupported platform source must fail capture");
        assert_eq!(stub_error.code, IpcErrorCode::Unsupported);
        assert!(
            stub_error.message.contains("unavailable on this platform"),
            "Unsupported capture must name the platform limitation: {}",
            stub_error.message
        );

        // The injectable fake must agree with the same capability contract.
        let fake = FakeBrowserSnapshotSource::new(FakeSnapshotBehavior::Unsupported);
        assert!(!fake.is_supported());
        assert!(fake.supported_formats().is_empty());
        let fake_error = fake
            .capture_snapshot("main-view", SnapshotOptions::png())
            .await
            .expect_err("Unsupported fake must fail capture");
        assert_eq!(fake_error.code, IpcErrorCode::Unsupported);
    }

    #[test]
    fn test_coordinator_duplicate_and_late_calls() {
        let (coordinator, rx) = SnapshotCallbackCoordinator::new();
        let snap1 = BrowserSnapshot::new(sample_valid_png_bytes(), SnapshotFormat::Png, 1, 1);
        let snap2 = BrowserSnapshot::new(vec![9], SnapshotFormat::Png, 2, 2);

        // First completion succeeds
        assert!(coordinator.complete(Ok(snap1)));
        assert_eq!(coordinator.call_count(), 1);

        // Duplicate completion fails
        assert!(!coordinator.complete(Ok(snap2)));
        assert_eq!(coordinator.call_count(), 2);

        // Receiver gets the first value
        let received = rx.blocking_recv().expect("Channel has message");
        let snapshot = received.expect("Snapshot ok");
        assert_eq!(snapshot.width, 1);
    }

    // A 2x display renders the snapshot at twice its point width, so the requested pixel
    // width is halved into points; a bad scale falls back to 1x.
    #[test]
    fn snapshot_width_points_divides_out_the_backing_scale() {
        assert_eq!(snapshot_width_points(2048, 2.0), 1024.0);
        assert_eq!(snapshot_width_points(1500, 3.0), 500.0);
        assert_eq!(snapshot_width_points(1024, 1.0), 1024.0);
        assert_eq!(snapshot_width_points(1024, 0.0), 1024.0);
        assert_eq!(snapshot_width_points(1024, f64::NAN), 1024.0);
    }
}
