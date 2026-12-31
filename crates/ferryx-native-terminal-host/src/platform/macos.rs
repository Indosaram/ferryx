//! macOS Platform Child View Compositor Target for Native Terminal.
//!
//! Provides a dedicated, layer-backed child NSView sibling placed directly below
//! the Tauri WKWebView inside the main NSWindow contentView so that DOM overlays
//! (toasts, modals, popovers) render naturally on top.
//!
//! # Safety Invariants
//!
//! 1. **Thread Affinity**: AppKit view hierarchy mutations (`addSubview`, `removeFromSuperview`,
//!    `setFrame`, `setWantsLayer`) must happen on the macOS main thread (`MainThreadMarker`).
//! 2. **Pointer Validity & Lifetime**: The Objective-C `FerryxNativeTerminalView` instance is owned
//!    by `MacosCompositorTarget` via a retained raw pointer for the lifetime of the host. Its
//!    underlying pointer remains valid and pinned in memory for raw-window-handle surface creation and lifetime.
//! 3. **Pointer Transparency**: `FerryxNativeTerminalView` overrides `-[NSView hitTest:]` to return
//!    `nil` (`None`), ensuring mouse/scroll/click events transparently reach the WKWebView and React UI below.
//! 4. **Teardown & Cleanup**: On `Drop` of `MacosCompositorTarget`, the view is removed from its superview
//!    and released on the main thread (dispatched to the main queue if dropped from a worker thread).

use std::ffi::c_void;
use std::ptr::NonNull;
use std::sync::Arc;

use objc2::rc::{Allocated, Retained};
use objc2::runtime::AnyObject;
use objc2::{define_class, msg_send, sel, ClassType, MainThreadMarker};
use objc2_app_kit::{NSColor, NSView, NSWindow, NSWindowOrderingMode};
use objc2_foundation::{NSPoint, NSRect, NSSize, NSString};
use objc2_quartz_core::CAMetalLayer;
use raw_window_handle::{
    AppKitDisplayHandle, AppKitWindowHandle, DisplayHandle, HandleError, HasDisplayHandle,
    HasWindowHandle, RawDisplayHandle, RawWindowHandle, WindowHandle,
};
use tauri::{Runtime, Window};

use crate::composition::{CompositorTargetKind, LogicalBounds, PlatformCompositorDescriptor};

static LOGGED_FIRST_RESPONDER_ERROR: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

fn log_first_responder_error_once(msg: &str) {
    if !LOGGED_FIRST_RESPONDER_ERROR.swap(true, std::sync::atomic::Ordering::Relaxed) {
        tracing::warn!("Native terminal first responder error: {msg}");
    }
}

use crate::error::NativeTerminalError;

/// The window owns the backing below both WebKit and transient Metal drawables, and carries the
/// terminal's background opacity (`RendererTheme::window_background`).
pub fn configure_window_background(window: &NSWindow, background: [f32; 4]) {
    let color = NSColor::colorWithSRGBRed_green_blue_alpha(
        background[0] as f64,
        background[1] as f64,
        background[2] as f64,
        background[3] as f64,
    );
    window.setBackgroundColor(Some(&color));
    window.setOpaque(background[3] >= 1.0);
}

define_class!(
    /// Custom NSView subclass that is completely pointer-transparent.
    /// Returning `None` from `hitTest:` allows all clicks and pointer interactions
    /// to fall through to the underlying WKWebView and React components.
    #[unsafe(super(NSView))]
    #[name = "FerryxNativeTerminalView"]
    pub struct FerryxNativeTerminalView;

    impl FerryxNativeTerminalView {
        #[unsafe(method(hitTest:))]
        fn hit_test(&self, _point: NSPoint) -> Option<&NSView> {
            // In AppKit, returning nil from hitTest: indicates this view does not consume
            // mouse events, passing them to views below it in the hierarchy.
            None
        }

        #[unsafe(method(isFlipped))]
        fn is_flipped(&self) -> bool {
            true
        }
    }
);

impl FerryxNativeTerminalView {
    pub fn window_backing_scale_factor(&self) -> f64 {
        let Some(window) = self.window() else {
            return 1.0;
        };
        let scale = window.backingScaleFactor();
        if scale.is_finite() && scale > 0.0 {
            scale
        } else {
            1.0
        }
    }
}

impl FerryxNativeTerminalView {
    /// Initializes a new instance with the given frame bounds.
    pub fn new(
        bounds: NSRect,
        mtm: MainThreadMarker,
    ) -> Result<Retained<Self>, NativeTerminalError> {
        let alloc: Allocated<Self> = mtm.alloc();
        let partial = alloc.set_ivars(());
        let view: Option<Retained<Self>> =
            unsafe { msg_send![super(partial), initWithFrame: bounds] };
        view.ok_or_else(|| {
            NativeTerminalError::GpuPipelineError(
                "Failed to initialize FerryxNativeTerminalView".into(),
            )
        })
    }
}

/// Safe handle implementing `HasWindowHandle` and `HasDisplayHandle` for wgpu surface creation.
pub struct NativeChildViewHandle {
    raw_view_ptr: NonNull<c_void>,
}

// SAFETY: Raw pointer to the retained NSView is immutable and safe to reference across threads.
unsafe impl Send for NativeChildViewHandle {}
unsafe impl Sync for NativeChildViewHandle {}

impl HasWindowHandle for NativeChildViewHandle {
    fn window_handle(&self) -> Result<WindowHandle<'_>, HandleError> {
        let handle = AppKitWindowHandle::new(self.raw_view_ptr);
        let raw = RawWindowHandle::AppKit(handle);
        // SAFETY: The raw AppKit window handle wraps a valid NSView pointer retained by MacosCompositorTarget.
        unsafe { Ok(WindowHandle::borrow_raw(raw)) }
    }
}

impl HasDisplayHandle for NativeChildViewHandle {
    fn display_handle(&self) -> Result<DisplayHandle<'_>, HandleError> {
        let handle = AppKitDisplayHandle::new();
        let raw = RawDisplayHandle::AppKit(handle);
        // SAFETY: AppKit display handle is stateless and always valid on macOS.
        unsafe { Ok(DisplayHandle::borrow_raw(raw)) }
    }
}

/// macOS native child compositor target managing the layer-backed child NSView.
pub struct MacosCompositorTarget {
    view_ptr: NonNull<c_void>,
    layer_ptr: NonNull<c_void>,
    handle: Arc<NativeChildViewHandle>,
    frame_latch: Arc<AppKitFrameLatch>,
}

/// Deduplicates identical AppKit frame applications for the child terminal view.
///
/// The key is the COMPUTED frame, never the incoming `LogicalBounds`. That distinction is
/// load-bearing: the AppKit frame is derived from the superview height and its flipped-ness, so
/// resizing the window moves the frame while the logical bounds are byte-for-byte unchanged.
/// Latching on the logical bounds would swallow that reposition and strand the surface at a
/// stale rectangle.
#[derive(Debug, Default)]
struct AppKitFrameLatch {
    last_applied: std::sync::Mutex<Option<[u64; 5]>>,
    revealed: std::sync::atomic::AtomicBool,
}

impl AppKitFrameLatch {
    /// Bit patterns, not tolerances: identical inputs recompute bit-identically, and any real
    /// change - even a single ULP - must reach AppKit instead of being rounded away by an epsilon.
    fn key(x: f64, y: f64, width: f64, height: f64, scale_factor: f64) -> [u64; 5] {
        [
            x.to_bits(),
            y.to_bits(),
            width.to_bits(),
            height.to_bits(),
            scale_factor.to_bits(),
        ]
    }

    fn needs_apply(&self, next: [u64; 5]) -> bool {
        let Ok(mut last) = self.last_applied.lock() else {
            // A poisoned lock must never freeze the surface at a stale position.
            return true;
        };
        if last.as_ref() == Some(&next) {
            return false;
        }
        *last = Some(next);
        true
    }

    /// True exactly once per hidden -> shown transition. `reveal` runs after every present, so
    /// without this each frame re-enters AppKit - and off the main thread that means enqueueing a
    /// main-queue block per frame. `invalidate` re-arms it because hiding must stay undoable.
    fn should_reveal(&self) -> bool {
        !self
            .revealed
            .swap(true, std::sync::atomic::Ordering::Relaxed)
    }

    fn invalidate(&self) {
        if let Ok(mut last) = self.last_applied.lock() {
            *last = None;
        }
        self.revealed
            .store(false, std::sync::atomic::Ordering::Relaxed);
    }
}

// SAFETY: `MacosCompositorTarget` owns the retained raw pointer to the `FerryxNativeTerminalView`.
// All AppKit UI interactions and drops are guarded or dispatched to the main thread.
unsafe impl Send for MacosCompositorTarget {}
unsafe impl Sync for MacosCompositorTarget {}

/// Positions the child view for `bounds`, or hides it when there is none.
///
/// Shared by both `update_viewport` paths so the main-thread and dispatched
/// branches cannot drift apart.
unsafe fn apply_viewport(
    view: &FerryxNativeTerminalView,
    bounds: Option<LogicalBounds>,
    latch: &AppKitFrameLatch,
) {
    unsafe {
        if let Some(window) = view.window() {
            configure_window_background(
                &window,
                crate::renderer::RendererTheme::from(
                    ferryx_terminal_types::preferences::cached_terminal_preferences().as_ref(),
                )
                .window_background(),
            );
        }
        let Some(bounds) = bounds else {
            // Hiding drops the applied frame so the next reveal re-applies unconditionally.
            latch.invalidate();
            view.setHidden(true);
            view.setFrame(NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(0.0, 0.0)));
            return;
        };
        let Some(superview) = view.superview() else {
            return;
        };
        let superview_bounds = superview.bounds();
        let is_flipped = superview.isFlipped();
        let appkit_frame = bounds.to_appkit_frame(superview_bounds.size.height, is_flipped);
        // Every frame re-sends the pane rectangle; without this each one is a setFrame plus a
        // layer reconfigure that moves the view to where it already is.
        if !latch.needs_apply(AppKitFrameLatch::key(
            appkit_frame.x,
            appkit_frame.y,
            appkit_frame.width,
            appkit_frame.height,
            bounds.scale_factor,
        )) {
            return;
        }
        view.setFrame(NSRect::new(
            NSPoint::new(appkit_frame.x, appkit_frame.y),
            NSSize::new(appkit_frame.width, appkit_frame.height),
        ));
        configure_terminal_layers(view, bounds.scale_factor);
    }
}

/// Applies the compositing properties that keep terminal pixels unresampled.
///
/// The terminal owns its CAMetalLayer sublayer, so this function is the only
/// UI-thread sync point for its frame and `contentsScale`; there is no KVO
/// observer copying the backing layer onto it.
///
/// The gravity and filter properties must NOT ride on the backing layer. Setting
/// them there is inert, which left the drawable stretched into the layer box and
/// every glyph resampled whenever the two disagreed -- the split-pane softness.
/// Walking the sublayers keeps a transient mismatch cropping one edge rather than
/// blurring the whole frame, and the mask below is what makes that crop real: without
/// it the oversized contents were drawn past the layer box instead.
///
/// `setDrawableSize:` is deliberately never sent: the backing layer does not
/// implement it and that call is the `199761a` SIGABRT.
unsafe fn configure_terminal_layers(view: &AnyObject, scale_factor: f64) {
    unsafe {
        let layer: Option<&AnyObject> = msg_send![view, layer];
        let Some(layer) = layer else {
            return;
        };

        let scale = if scale_factor.is_finite() && scale_factor > 0.0 {
            scale_factor
        } else {
            1.0
        };
        let _: () = msg_send![layer, setContentsScale: scale];

        let sublayers: Option<&AnyObject> = msg_send![layer, sublayers];
        let Some(sublayers) = sublayers else {
            return;
        };
        let count: usize = msg_send![sublayers, count];
        let gravity = NSString::from_str("topLeft");
        let nearest = NSString::from_str("nearest");
        for index in 0..count {
            let sublayer: Option<&AnyObject> = msg_send![sublayers, objectAtIndex: index];
            let Some(sublayer) = sublayer else {
                continue;
            };
            // `drawableSize` is CAMetalLayer-only, so it identifies the render
            // target without depending on wgpu's generated subclass name.
            let is_metal_layer: bool = msg_send![sublayer, respondsToSelector: sel!(drawableSize)];
            if !is_metal_layer {
                continue;
            }
            // The terminal owns this layer, so nothing observes the backing layer on its
            // behalf: sync frame and scale directly. No `setDrawableSize` here; that
            // remains the GPU thread's configure call.
            let view_bounds: NSRect = msg_send![view, bounds];
            let _: () = msg_send![sublayer, setFrame: view_bounds];
            // Keeps the layer's rendering inside this pane's bounds. This is a guard, not the
            // fix for the border sliver: CoreAnimation already clips layer contents to the
            // layer's own bounds, and window captures measured zero pixels outside the pane
            // with masking off, on both plain CALayer and CAMetalLayer at
            // `contentsGravity = topLeft` with an oversized drawable. In every recorded
            // resize trace the drawable also matched the frame exactly (frameW 448 -> drawW
            // 896, overX/overY 0.0), so the surplus that this mask would crop was not
            // actually observed. The visible seam at load time came from the pane rect being
            // snapped inward before attach, leaving the transparent DOM hole uncovered above
            // the native surface; `snapBoundsToDevicePixels` now snaps outward instead. Keep
            // the mask as cheap insurance for a genuinely oversized drawable, and keep this
            // note honest about which mechanism it does and does not address.
            let _: () = msg_send![sublayer, setMasksToBounds: true];
            let _: () = msg_send![sublayer, setContentsScale: scale];
            let _: () = msg_send![sublayer, setContentsGravity: &*gravity];
            let _: () = msg_send![sublayer, setMagnificationFilter: &*nearest];
            let _: () = msg_send![sublayer, setMinificationFilter: &*nearest];
        }
    }
}

impl MacosCompositorTarget {
    /// Creates a layer-backed child view above WKWebView in the window content view.
    pub fn new<R: Runtime>(window: &Window<R>) -> Result<Self, NativeTerminalError> {
        let raw_ns_window = window.ns_window().map_err(|e| {
            NativeTerminalError::GpuPipelineError(format!("Failed to get NSWindow: {e}"))
        })?;

        if raw_ns_window.is_null() {
            return Err(NativeTerminalError::GpuPipelineError(
                "NSWindow pointer is null".into(),
            ));
        }

        // SAFETY: NSWindow pointer was retrieved from Tauri window.
        // We obtain the MainThreadMarker to safely interact with AppKit UI classes.
        let mtm = MainThreadMarker::new().ok_or_else(|| {
            NativeTerminalError::GpuPipelineError(
                "MacosCompositorTarget must be initialized on the main thread".into(),
            )
        })?;

        let ns_window: &NSWindow = unsafe { &*(raw_ns_window as *const NSWindow) };
        configure_window_background(
            ns_window,
            crate::renderer::RendererTheme::from(
                ferryx_terminal_types::preferences::cached_terminal_preferences().as_ref(),
            )
            .window_background(),
        );
        let content_view = ns_window.contentView().ok_or_else(|| {
            NativeTerminalError::GpuPipelineError("NSWindow has no contentView".into())
        })?;

        let bounds: NSRect = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(0.0, 0.0));

        // Instantiate the pointer-transparent custom NSView
        let view = FerryxNativeTerminalView::new(bounds, mtm)?;

        // Configure layer-backing
        view.setWantsLayer(true);
        let backing_scale = view.window_backing_scale_factor();
        let layer: Option<&AnyObject> = unsafe { msg_send![&view, layer] };
        if let Some(layer) = layer {
            unsafe {
                // The layer draws nothing itself; the window backdrop below it must show through.
                let _: () = msg_send![layer, setOpaque: false];
            }
        }
        // The terminal owns its CAMetalLayer instead of letting wgpu's raw-window-metal
        // path create one: that path registers KVO observers on the view's backing layer and
        // deregisters them from whichever thread drops the wgpu Surface, while the UI thread
        // mutates the same layer during resize. A dedicated layer carries no observers, and
        // `configure_terminal_layers` syncs its frame and scale on the UI thread.
        let metal_layer = CAMetalLayer::new();
        metal_layer.setContentsScale(backing_scale);
        if let Some(layer) = layer {
            unsafe {
                let _: () = msg_send![layer, addSublayer: &*metal_layer];
            }
        }
        unsafe { configure_terminal_layers(&view, backing_scale) };

        // Initially hidden until an active terminal layout is positioned
        view.setHidden(true);

        // Add child view positioned below the WKWebView so that DOM overlays (toasts,
        // modals, popovers) with opaque backgrounds render naturally on top of the
        // native terminal surface.
        content_view.addSubview_positioned_relativeTo(&view, NSWindowOrderingMode::Below, None);

        let raw_view_ptr =
            NonNull::new(Retained::into_raw(view) as *mut c_void).ok_or_else(|| {
                NativeTerminalError::GpuPipelineError("Child view pointer is null".into())
            })?;

        let raw_layer_ptr = NonNull::new(Retained::into_raw(metal_layer) as *mut c_void)
            .ok_or_else(|| {
                NativeTerminalError::GpuPipelineError("Metal layer pointer is null".into())
            })?;

        let handle = Arc::new(NativeChildViewHandle { raw_view_ptr });

        Ok(Self {
            view_ptr: raw_view_ptr,
            layer_ptr: raw_layer_ptr,
            handle,
            frame_latch: Arc::new(AppKitFrameLatch::default()),
        })
    }

    /// Returns the raw-window-handle target for wgpu surface creation.
    pub fn surface_target(&self) -> Arc<NativeChildViewHandle> {
        Arc::clone(&self.handle)
    }

    /// Raw pointer of the terminal-owned CAMetalLayer for wgpu surface creation.
    pub fn surface_layer_ptr(&self) -> *mut c_void {
        self.layer_ptr.as_ptr()
    }

    /// Returns the target descriptor for this platform compositor target.
    pub fn descriptor(&self) -> PlatformCompositorDescriptor {
        PlatformCompositorDescriptor {
            target_kind: CompositorTargetKind::NativeChildView,
            pointer_transparent: true,
            layer_backed: true,
        }
    }

    /// Sets the child view frame to match the active terminal viewport in AppKit coordinates.
    /// When `bounds` is None, the view is hidden and zeroed out so it cannot intercept events.
    pub fn update_viewport(&self, bounds: Option<LogicalBounds>) {
        let view_ptr = self.view_ptr.as_ptr() as usize;
        if let Some(mtm) = MainThreadMarker::new() {
            let _ = mtm;
            let view = unsafe { &*(view_ptr as *const FerryxNativeTerminalView) };
            unsafe { apply_viewport(view, bounds, &self.frame_latch) };
        } else {
            let latch = Arc::clone(&self.frame_latch);
            dispatch2::DispatchQueue::main().exec_async(move || unsafe {
                apply_viewport(
                    &*(view_ptr as *const FerryxNativeTerminalView),
                    bounds,
                    &latch,
                )
            });
        }
    }

    pub fn restore_webview_first_responder<R: Runtime>(&self, window: &Window<R>) {
        let view_ptr = self.view_ptr.as_ptr() as usize;
        let window_clone = window.clone();
        let restore = move || unsafe {
            let view = &*(view_ptr as *const FerryxNativeTerminalView);
            let Some(ns_window) = view.window() else {
                log_first_responder_error_once("child view has no window");
                return;
            };

            let raw_webview_view = match window_clone.ns_view() {
                Ok(ptr) if !ptr.is_null() => ptr,
                Ok(_) => {
                    log_first_responder_error_once("webview NSView pointer is null");
                    return;
                }
                Err(err) => {
                    log_first_responder_error_once(&format!("failed to get webview NSView: {err}"));
                    return;
                }
            };

            let webview_view = match Retained::retain(raw_webview_view as *mut NSView) {
                Some(view) => view,
                None => {
                    log_first_responder_error_once("failed to retain webview NSView");
                    return;
                }
            };

            // Live evidence (2026-08-28): calling makeFirstResponder unconditionally after
            // every presented frame steals first responder from the webview's inner key-handling
            // view on the echo repaint, so only the first keystroke after each click ever reached
            // the DOM. Skip the restore when focus is already anywhere inside the webview hierarchy.
            let first_responder_inside_webview = match ns_window.firstResponder() {
                Some(responder) => match responder.downcast_ref::<NSView>() {
                    Some(fr_view) => {
                        std::ptr::eq(fr_view, &*webview_view)
                            || fr_view.isDescendantOf(&webview_view)
                    }
                    None => false,
                },
                None => false,
            };
            if first_responder_inside_webview {
                return;
            }

            let _ = ns_window.makeFirstResponder(Some(&webview_view));
        };

        if let Some(_mtm) = MainThreadMarker::new() {
            restore();
        } else {
            dispatch2::DispatchQueue::main().exec_async(restore);
        }
    }

    /// Reveals the child view by unhiding it. Must only be called after
    /// the first rendered frame has been presented.
    pub fn reveal(&self) {
        if !self.frame_latch.should_reveal() {
            return;
        }
        let view_ptr = self.view_ptr.as_ptr() as usize;
        if let Some(mtm) = MainThreadMarker::new() {
            let _ = mtm;
            let view = unsafe { &*(view_ptr as *const FerryxNativeTerminalView) };
            unsafe { raise_above_terminal_siblings(view) };
            view.setHidden(false);
            trace_revealed_view(view);
        } else {
            dispatch2::DispatchQueue::main().exec_async(move || unsafe {
                let view = &*(view_ptr as *const FerryxNativeTerminalView);
                raise_above_terminal_siblings(view);
                view.setHidden(false);
                trace_revealed_view(view);
            });
        }
    }
}

/// Moves a view that is being revealed directly above every other terminal view, which keeps it
/// below the web view because terminal views are always inserted beneath it.
///
/// `new` inserts each child view at the back of the content view, so a surface created after
/// another one sits beneath it. When the older view is still visible (a pane that was replaced
/// but not yet released), it covers the newly revealed one and the pane shows frozen pixels
/// while input and output keep flowing. Measured in the 2026-10-08 boot trace: the target view
/// was revealed under visible older siblings with overlapping frames.
///
/// Must run on the main thread.
unsafe fn raise_above_terminal_siblings(view: &FerryxNativeTerminalView) {
    unsafe {
        let Some(parent) = view.superview() else {
            return;
        };
        let terminal_class = FerryxNativeTerminalView::class();
        let children = parent.subviews();
        let mut view_index = None;
        let mut topmost_other_terminal = None;
        for (index, sibling) in children.iter().enumerate() {
            if std::ptr::eq(&*sibling, &**view) {
                view_index = Some(index);
                continue;
            }
            let is_terminal: bool = msg_send![&*sibling, isKindOfClass: terminal_class];
            if is_terminal {
                topmost_other_terminal = Some((index, sibling));
            }
        }
        let (Some(view_index), Some((other_index, other))) = (view_index, topmost_other_terminal)
        else {
            return;
        };
        if other_index > view_index {
            parent.addSubview_positioned_relativeTo(
                view,
                NSWindowOrderingMode::Above,
                Some(&other),
            );
        }
    }
}

// Capture only geometry and compositor state, once per hidden-to-visible transition.
// AppKit is read on the main thread; file I/O is offloaded to the blocking pool.
fn trace_revealed_view(view: &FerryxNativeTerminalView) {
    let Some(_mtm) = MainThreadMarker::new() else {
        return;
    };
    fn collect(node: &NSView, views: &mut Vec<serde_json::Value>) {
        let frame = node.frame();
        views.push(serde_json::json!({
            "viewPtr": format!("{node:p}"),
            "hidden": node.isHidden(),
            "frame": [frame.origin.x, frame.origin.y, frame.size.width, frame.size.height],
        }));
        if views.len() < 8 {
            if let Some(parent) = unsafe { node.superview() } {
                collect(&parent, views);
            }
        }
    }
    let mut views = Vec::new();
    collect(view, &mut views);
    // SAFETY: The main-thread marker above guards all AppKit reads. The view owns
    // its backing layer; returned siblings and sublayers stay retained by their
    // arrays throughout capture. drawableSize is read only after selector probing.
    let details = unsafe {
        let mut siblings = Vec::new();
        let mut sibling_count = 0;
        if let Some(parent) = view.superview() {
            let children = parent.subviews();
            sibling_count = children.len();
            for (index, sibling) in children.iter().take(32).enumerate() {
                let frame = sibling.frame();
                let class: &objc2::runtime::AnyClass = msg_send![&*sibling, class];
                siblings.push(serde_json::json!({
                    "index": index,
                    "viewPtr": format!("{:p}", &*sibling),
                    "class": class.name().to_string_lossy(),
                    "target": std::ptr::eq(&*sibling, &**view),
                    "hidden": sibling.isHidden(),
                    "opaque": sibling.isOpaque(),
                    "alpha": sibling.alphaValue(),
                    "frame": [frame.origin.x, frame.origin.y, frame.size.width, frame.size.height],
                }));
            }
        }
        let backing: Option<&AnyObject> = msg_send![view, layer];
        let mut metal_layers = Vec::new();
        let backing = backing.map(|layer| {
            let frame: NSRect = msg_send![layer, frame];
            let bounds: NSRect = msg_send![layer, bounds];
            let hidden: bool = msg_send![layer, isHidden];
            let opaque: bool = msg_send![layer, isOpaque];
            let opacity: f32 = msg_send![layer, opacity];
            let sublayers: Option<&AnyObject> = msg_send![layer, sublayers];
            let count: usize = sublayers.map_or(0, |layers| msg_send![layers, count]);
            if let Some(layers) = sublayers {
                for index in 0..count.min(8) {
                    let sublayer: &AnyObject = msg_send![layers, objectAtIndex: index];
                    let is_metal: bool = msg_send![sublayer, respondsToSelector: sel!(drawableSize)];
                    if !is_metal {
                        continue;
                    }
                    let frame: NSRect = msg_send![sublayer, frame];
                    let bounds: NSRect = msg_send![sublayer, bounds];
                    let hidden: bool = msg_send![sublayer, isHidden];
                    let drawable_size: NSSize = msg_send![sublayer, drawableSize];
                    metal_layers.push(serde_json::json!({
                        "index": index,
                        "layerPtr": format!("{sublayer:p}"),
                        "hidden": hidden,
                        "frame": [frame.origin.x, frame.origin.y, frame.size.width, frame.size.height],
                        "bounds": [bounds.origin.x, bounds.origin.y, bounds.size.width, bounds.size.height],
                        "drawableSize": [drawable_size.width, drawable_size.height],
                    }));
                }
            }
            serde_json::json!({
                "layerPtr": format!("{layer:p}"),
                "hidden": hidden,
                "opaque": opaque,
                "opacity": opacity,
                "frame": [frame.origin.x, frame.origin.y, frame.size.width, frame.size.height],
                "bounds": [bounds.origin.x, bounds.origin.y, bounds.size.width, bounds.size.height],
                "sublayerCount": count,
            })
        });
        let window = view.window().map(|window| {
            serde_json::json!({
                "windowPtr": format!("{:p}", &*window),
                "visible": window.isVisible(),
                "miniaturized": window.isMiniaturized(),
            })
        });
        serde_json::json!({
            "viewPtr": format!("{view:p}"),
            "views": views,
            "siblings": siblings,
            "siblingCount": sibling_count,
            "backingLayer": backing,
            "metalLayers": metal_layers,
            "window": window,
        })
    };
    tauri::async_runtime::spawn_blocking(ferryx_foundation::task::boxed_job(move || {
        let _ = ferryx_foundation::boot_trace::append_boot_trace(
            &ferryx_foundation::boot_trace::boot_trace_path(),
            "native.revealed.geometry",
            &details,
            1024 * 1024,
        );
    }));
}
impl Drop for MacosCompositorTarget {
    fn drop(&mut self) {
        let raw_view_ptr = self.view_ptr.as_ptr() as usize;
        let raw_layer_ptr = self.layer_ptr.as_ptr() as usize;
        if let Some(mtm) = MainThreadMarker::new() {
            let _ = mtm;
            unsafe {
                if let Some(view) =
                    Retained::from_raw(raw_view_ptr as *mut FerryxNativeTerminalView)
                {
                    view.removeFromSuperview();
                }
                let _ = Retained::from_raw(raw_layer_ptr as *mut CAMetalLayer);
            }
        } else {
            // When dropping from a worker thread, dispatch removeFromSuperview and release to main queue.
            dispatch2::DispatchQueue::main().exec_async(move || unsafe {
                if let Some(view) =
                    Retained::from_raw(raw_view_ptr as *mut FerryxNativeTerminalView)
                {
                    view.removeFromSuperview();
                }
                let _ = Retained::from_raw(raw_layer_ptr as *mut CAMetalLayer);
            });
        }
    }
}

#[cfg(test)]
mod appkit_frame_latch_tests {
    use super::AppKitFrameLatch;

    #[test]
    fn repeated_identical_frames_apply_once() {
        let latch = AppKitFrameLatch::default();
        let frame = AppKitFrameLatch::key(10.0, 20.0, 800.0, 480.0, 2.0);
        assert!(
            latch.needs_apply(frame),
            "the first frame must reach AppKit"
        );
        for tick in 0..64 {
            assert!(
                !latch.needs_apply(frame),
                "identical frame {tick} must not be re-applied"
            );
        }
    }

    #[test]
    fn recomputed_origin_under_a_resized_superview_still_applies() {
        // The regression this guards is latching on LogicalBounds instead of the computed frame:
        // a superview height change moves the flipped-Y origin while the logical rect is identical,
        // so a bounds-keyed latch would strand the surface at the old position.
        let latch = AppKitFrameLatch::default();
        let before = AppKitFrameLatch::key(0.0, 100.0, 800.0, 480.0, 2.0);
        let after = AppKitFrameLatch::key(0.0, 260.0, 800.0, 480.0, 2.0);
        assert!(latch.needs_apply(before));
        assert!(
            latch.needs_apply(after),
            "a recomputed origin must reach AppKit"
        );
    }

    #[test]
    fn scale_factor_change_alone_applies() {
        let latch = AppKitFrameLatch::default();
        let at_1x = AppKitFrameLatch::key(0.0, 0.0, 800.0, 480.0, 1.0);
        let at_2x = AppKitFrameLatch::key(0.0, 0.0, 800.0, 480.0, 2.0);
        assert!(latch.needs_apply(at_1x));
        assert!(
            latch.needs_apply(at_2x),
            "moving between displays changes contentsScale and must reach AppKit"
        );
    }

    #[test]
    fn invalidate_forces_the_next_frame_through() {
        let latch = AppKitFrameLatch::default();
        let frame = AppKitFrameLatch::key(4.0, 8.0, 100.0, 50.0, 2.0);
        assert!(latch.needs_apply(frame));
        assert!(!latch.needs_apply(frame));
        latch.invalidate();
        assert!(
            latch.needs_apply(frame),
            "hiding must force the next reveal to re-apply its frame"
        );
    }
}

#[cfg(test)]
mod reveal_latch_tests {
    use super::AppKitFrameLatch;

    #[test]
    fn first_reveal_maps_and_the_rest_are_dropped() {
        let latch = AppKitFrameLatch::default();
        assert!(latch.should_reveal(), "the first present must map the view");
        for _ in 0..64 {
            assert!(
                !latch.should_reveal(),
                "a steady stream of presents must not re-enter AppKit"
            );
        }
    }

    #[test]
    fn hiding_re_arms_so_the_view_can_come_back() {
        let latch = AppKitFrameLatch::default();
        assert!(latch.should_reveal());
        assert!(!latch.should_reveal());
        // update_viewport(None) hides the view and invalidates; a one-shot latch would
        // strand it hidden forever.
        latch.invalidate();
        assert!(
            latch.should_reveal(),
            "a hidden view must be revealable again"
        );
    }
}
