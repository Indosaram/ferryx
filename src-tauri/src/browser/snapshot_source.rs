//! Desktop Tauri webview snapshot source.
//!
//! Pure snapshot trait, types, callback coordinator and fakes live in
//! `ferryx_browser_host::browser::snapshot_source`.

pub use ferryx_browser_host::browser::snapshot_source::*;

#[cfg(all(feature = "desktop", target_os = "macos"))]
use crate::browser::BrowserError;
#[cfg(any(feature = "desktop", target_os = "macos"))]
use crate::ipc::error::IpcError;
#[cfg(any(
    target_os = "macos",
    all(
        feature = "desktop",
        not(any(target_os = "macos", target_os = "windows", target_os = "linux"))
    )
))]
use crate::ipc::error::IpcErrorCode;
#[cfg(feature = "desktop")]
use std::future::Future;
#[cfg(feature = "desktop")]
use std::pin::Pin;
#[cfg(feature = "desktop")]
use std::sync::Arc;
#[cfg(feature = "desktop")]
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
            let Some(left) =
                crate::browser::agent::service::approval_reshow_left(std::time::Instant::now())
            else {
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

