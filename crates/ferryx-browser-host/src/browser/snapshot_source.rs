use crate::browser::BrowserError;
use ferryx_foundation::ipc_error::{IpcError, IpcErrorCode};
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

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
    fn wait_post_approval_reshow<'a>(&'a self) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>> {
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
                    ferryx_foundation::task::spawn(async move {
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
                    ferryx_foundation::task::spawn(async move {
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
