//! Linux Platform Compositor Target for Native Terminal.
//!
//! Provides an X11/Wayland composition surface target implementing `HasWindowHandle`
//! and `HasDisplayHandle` for wgpu surface creation.
//!
//! # Safety Invariants
//!
//! 1. **Handle Lifetime**: The `NativeChildViewHandle` retains the X11 Window/Wayland surface
//!    handle obtained from the parent window, valid for the lifetime of the compositor target.
//! 2. **Thread Safety**: Linux window and display handles are safe to borrow and query across threads.
//! 3. **Capability Reporting**: A session with a real isolated child -- an `InputOutput` window
//!    under X11/XWayland, a `wl_subsurface` under native Wayland -- reports layer-backed and
//!    pointer-transparent for that child. A session whose child could not be created (no
//!    `wl_subcompositor`, `FERRYX_DISABLE_WAYLAND_SUBSURFACE=1`, or a failed X11 child) has only
//!    the whole parent GTK window left as a surface, which nothing positions at the pane and
//!    nothing clips to it, so it reports that whole-window surface truthfully and fails
//!    composition instead of claiming child-surface capabilities it does not have;
//!    `LinuxChildSurfaceAbsence` names the cause.

use std::collections::BTreeMap;
use std::ffi::{c_int, c_long, c_uint, c_ulong, c_void};
use std::ptr::NonNull;
use std::sync::{Arc, Mutex, Once};

use raw_window_handle::{
    DisplayHandle, HandleError, HasDisplayHandle, HasWindowHandle, RawDisplayHandle,
    RawWindowHandle, WaylandDisplayHandle, WaylandWindowHandle, WindowHandle, XlibDisplayHandle,
    XlibWindowHandle,
};
use tauri::{Runtime, Window};

use crate::child_surface::{
    ChildSurfaceGeometry, ChildSurfaceVisibility, GeometryLatch, WaylandSubsurfaceGeometry,
};
use crate::composition::{CompositorTargetKind, LogicalBounds, PlatformCompositorDescriptor};
use crate::error::NativeTerminalError;
use crate::platform::wayland_child::WaylandChild;
use crate::platform::ExposedHandler;

const COPY_FROM_PARENT: c_ulong = 0;
const SHAPE_INPUT: c_int = 2;
const SHAPE_SET: c_int = 0;

#[link(name = "X11")]
unsafe extern "C" {
    fn XCreateSimpleWindow(
        display: *mut c_void,
        parent: c_ulong,
        x: c_int,
        y: c_int,
        width: u32,
        height: u32,
        border_width: u32,
        border: c_ulong,
        background: c_ulong,
    ) -> c_ulong;
    fn XMoveResizeWindow(
        display: *mut c_void,
        window: c_ulong,
        x: c_int,
        y: c_int,
        width: u32,
        height: u32,
    ) -> c_int;
    fn XMapWindow(display: *mut c_void, window: c_ulong) -> c_int;
    fn XRaiseWindow(display: *mut c_void, window: c_ulong) -> c_int;
    fn XUnmapWindow(display: *mut c_void, window: c_ulong) -> c_int;
    fn XDestroyWindow(display: *mut c_void, window: c_ulong) -> c_int;
    fn XQueryTree(
        display: *mut c_void,
        window: c_ulong,
        root_return: *mut c_ulong,
        parent_return: *mut c_ulong,
        children_return: *mut *mut c_ulong,
        nchildren_return: *mut c_uint,
    ) -> c_int;
    fn XFree(data: *mut c_void) -> c_int;
    fn XFlush(display: *mut c_void) -> c_int;
    fn XSelectInput(display: *mut c_void, window: c_ulong, event_mask: c_long) -> c_int;
    fn XSync(display: *mut c_void, discard: c_int) -> c_int;
    fn XNextRequest(display: *mut c_void) -> c_ulong;
    fn XGetWindowAttributes(
        display: *mut c_void,
        window: c_ulong,
        attributes: *mut XWindowAttributes,
    ) -> c_int;
}

#[link(name = "Xext")]
unsafe extern "C" {
    fn XShapeCombineRectangles(
        display: *mut c_void,
        window: c_ulong,
        kind: c_int,
        x_off: c_int,
        y_off: c_int,
        rectangles: *const c_void,
        n_rects: c_int,
        op: c_int,
        ordering: c_int,
    );
}

#[link(name = "gdk-3")]
unsafe extern "C" {
    fn gdk_window_add_filter(
        window: *mut c_void,
        function: Option<unsafe extern "C" fn(*mut c_void, *mut c_void, *mut c_void) -> c_int>,
        data: *mut c_void,
    );
    fn gdk_x11_get_default_xdisplay() -> *mut c_void;
}

const VISIBILITY_CHANGE_MASK: c_long = 1 << 16;
const VISIBILITY_NOTIFY: c_int = 15;
const VISIBILITY_FULLY_OBSCURED: c_int = 2;
const IS_VIEWABLE: c_int = 2;
const GDK_FILTER_CONTINUE: c_int = 0;

#[repr(C)]
struct XWindowAttributes {
    _geometry: [c_int; 6],
    _visual: *mut c_void,
    _root: c_ulong,
    _class_and_gravity: [c_int; 4],
    _backing: [c_ulong; 2],
    _save_under: c_int,
    _colormap: c_ulong,
    _map_installed: c_int,
    map_state: c_int,
    _event_masks: [c_long; 3],
    _override_redirect: c_int,
    _screen: *mut c_void,
}

#[repr(C)]
struct XVisibilityEvent {
    event_type: c_int,
    serial: c_ulong,
    _send_event: c_int,
    _display: *mut c_void,
    window: c_ulong,
    state: c_int,
}

/// What a child window does when the server shows it again.
struct Exposure {
    /// GDK's own connection, whose events the main loop reads.
    gdk_display: *mut c_void,
    /// Events up to this request of GDK's connection are answered by the frame `reveal` asked for.
    covered_before: c_ulong,
    redraw: ExposedHandler,
}

// SAFETY: the display pointer is GDK's default display, which lives as long as the process and is
// only used on the GTK main thread.
unsafe impl Send for Exposure {}

static EXPOSURES: Mutex<BTreeMap<c_ulong, Exposure>> = Mutex::new(BTreeMap::new());

/// Redraws a child window the server started to show: X11 kept no pixels while the child, the app's
/// window or the window manager's frame around it was unmapped, and only the child's own
/// VisibilityNotify reports all three.
///
/// SAFETY: `xevent` is the `XEvent` GDK is about to handle, valid for this call.
unsafe extern "C" fn redraw_exposed_child(
    xevent: *mut c_void,
    _event: *mut c_void,
    _data: *mut c_void,
) -> c_int {
    // SAFETY: every XEvent starts with its type, and this type has the layout read here.
    let event = unsafe {
        if *xevent.cast::<c_int>() != VISIBILITY_NOTIFY {
            return GDK_FILTER_CONTINUE;
        }
        &*xevent.cast::<XVisibilityEvent>()
    };
    if event.state != VISIBILITY_FULLY_OBSCURED {
        let redraw = EXPOSURES.lock().ok().and_then(|exposures| {
            let exposure = exposures.get(&event.window)?;
            (event.serial >= exposure.covered_before).then(|| exposure.redraw.clone())
        });
        if let Some(redraw) = redraw {
            redraw();
        }
    }
    GDK_FILTER_CONTINUE
}

/// Makes GDK receive the child's visibility changes and pass them to the filter above.
///
/// The child belongs to a connection of its own, which tao opens for every display handle and
/// nobody reads events from. The server reports a window's changes to every connection that asks.
///
/// GDK is used by one thread only, so this must run on the GTK main thread.
fn watch_exposed_child(child: &X11Child, redraw: ExposedHandler) {
    static WATCH: Once = Once::new();
    // SAFETY: called on the GTK main thread; a null window means every event, and the filter is a
    // static function that is never removed.
    WATCH.call_once(|| unsafe {
        gdk_window_add_filter(
            std::ptr::null_mut(),
            Some(redraw_exposed_child),
            std::ptr::null_mut(),
        );
    });
    // SAFETY: called on the GTK main thread with an X11 window, so GDK's default display is an X11
    // one. The first sync makes the child known to the server before the other connection names it,
    // and the last one ends that connection's only request about it while the child still exists:
    // GDK ends the process on a BadWindow.
    let gdk_display = unsafe {
        XSync(child.display, 0);
        let gdk_display = gdk_x11_get_default_xdisplay();
        if gdk_display.is_null() {
            return;
        }
        XSelectInput(gdk_display, child.window, VISIBILITY_CHANGE_MASK);
        XSync(gdk_display, 0);
        gdk_display
    };
    if let Ok(mut exposures) = EXPOSURES.lock() {
        exposures.insert(
            child.window,
            Exposure {
                gdk_display,
                covered_before: 0,
                redraw,
            },
        );
    }
}

struct X11Child {
    display: *mut c_void,
    window: c_ulong,
}

// SAFETY: the child window and its display connection are only touched from the Tauri main
// thread, and the pointers stay valid for the lifetime of the compositor target.
unsafe impl Send for X11Child {}
unsafe impl Sync for X11Child {}

impl X11Child {
    fn create(display: *mut c_void, parent: c_ulong) -> Option<Self> {
        if display.is_null() || parent == 0 {
            return None;
        }
        // SAFETY: `display` is the live Xlib connection owned by GTK and `parent` is the
        // Tauri window returned by tao, both valid for the duration of this call.
        let window = unsafe {
            XCreateSimpleWindow(
                display,
                parent,
                0,
                0,
                1,
                1,
                0,
                COPY_FROM_PARENT,
                COPY_FROM_PARENT,
            )
        };
        if window == 0 {
            return None;
        }
        // SAFETY: an empty input rectangle list makes the child ignore pointer events so
        // WebKit keeps receiving them; the child window was just created above.
        unsafe {
            XShapeCombineRectangles(
                display,
                window,
                SHAPE_INPUT,
                0,
                0,
                std::ptr::null(),
                0,
                SHAPE_SET,
                0,
            );
            XFlush(display);
        }
        Some(Self { display, window })
    }

    /// Whether the window and everything around it is mapped. Waits for the server.
    fn is_viewable(&self) -> bool {
        let mut attributes = std::mem::MaybeUninit::<XWindowAttributes>::zeroed();
        // SAFETY: the struct has Xlib's layout, zeroes are valid for it, and the child window and
        // display stay valid until drop.
        unsafe {
            XGetWindowAttributes(self.display, self.window, attributes.as_mut_ptr()) != 0
                && attributes.assume_init().map_state == IS_VIEWABLE
        }
    }
}

impl Drop for X11Child {
    fn drop(&mut self) {
        // The handler is dropped only after the lock is released.
        let _exposure = EXPOSURES
            .lock()
            .ok()
            .and_then(|mut exposures| exposures.remove(&self.window));
        // SAFETY: the window was created by `X11Child::create` and is destroyed exactly once.
        unsafe {
            XUnmapWindow(self.display, self.window);
            XDestroyWindow(self.display, self.window);
            XFlush(self.display);
        }
    }
}

#[derive(Debug, Clone)]
enum LinuxWindowHandleInner {
    Xlib {
        window: c_ulong,
        /// An Xlib visual ID, or 0 if unknown (`raw-window-handle` uses a plain `c_ulong`
        /// here).
        visual_id: c_ulong,
    },
    // No `Xcb` arm: tao's Linux backend only ever hands back an Xlib or Wayland handle, so an
    // XCB pair would be unreachable. Leaving one would also re-open the silent degradation this
    // module now reports explicitly, because an unconverted pair used to fall through to the
    // no-child path. An XCB handle now fails loudly at construction instead.
    Wayland {
        surface: NonNull<c_void>,
    },
}

#[derive(Debug, Clone)]
enum LinuxDisplayHandleInner {
    Xlib {
        display: Option<NonNull<c_void>>,
        screen: c_int,
    },
    // See `LinuxWindowHandleInner`: tao never reports an XCB connection on Linux.
    Wayland {
        display: NonNull<c_void>,
    },
}

/// Safe handle implementing `HasWindowHandle` and `HasDisplayHandle` for wgpu surface creation on Linux.
pub struct NativeChildViewHandle {
    window_inner: LinuxWindowHandleInner,
    display_inner: LinuxDisplayHandleInner,
}

// SAFETY: Linux display and window handles/pointers are safe to send and reference across threads.
unsafe impl Send for NativeChildViewHandle {}
unsafe impl Sync for NativeChildViewHandle {}

impl HasWindowHandle for NativeChildViewHandle {
    fn window_handle(&self) -> Result<WindowHandle<'_>, HandleError> {
        let raw = match &self.window_inner {
            LinuxWindowHandleInner::Xlib { window, visual_id } => {
                let mut handle = XlibWindowHandle::new(*window);
                handle.visual_id = *visual_id;
                RawWindowHandle::Xlib(handle)
            }
            LinuxWindowHandleInner::Wayland { surface } => {
                let handle = WaylandWindowHandle::new(*surface);
                RawWindowHandle::Wayland(handle)
            }
        };
        // SAFETY: The raw window handle is borrowed from a valid initialized Linux window target.
        unsafe { Ok(WindowHandle::borrow_raw(raw)) }
    }
}

impl HasDisplayHandle for NativeChildViewHandle {
    fn display_handle(&self) -> Result<DisplayHandle<'_>, HandleError> {
        let raw = match &self.display_inner {
            LinuxDisplayHandleInner::Xlib { display, screen } => {
                let handle = XlibDisplayHandle::new(*display, *screen);
                RawDisplayHandle::Xlib(handle)
            }
            LinuxDisplayHandleInner::Wayland { display } => {
                let handle = WaylandDisplayHandle::new(*display);
                RawDisplayHandle::Wayland(handle)
            }
        };
        // SAFETY: The raw display handle wraps a valid Linux X11/Wayland display connection.
        unsafe { Ok(DisplayHandle::borrow_raw(raw)) }
    }
}

enum LinuxChild {
    X11(X11Child),
    Wayland(WaylandChild),
}

/// Descriptor for a Linux target that owns an isolated child surface: an X11 child window or a
/// `wl_subsurface`, both created with an empty input region, so the child clips rendering to the
/// pane and passes pointer events through to the webview.
pub const fn child_surface_descriptor() -> PlatformCompositorDescriptor {
    PlatformCompositorDescriptor {
        target_kind: CompositorTargetKind::LinuxChildWindow,
        pointer_transparent: true,
        layer_backed: true,
    }
}

/// Descriptor for a Linux target with no isolated child surface.
///
/// Without a child, the only surface wgpu can render into is the whole parent GTK window: nothing
/// clips it to the pane, nothing positions it there (see `LinuxCompositorTarget::update_viewport`),
/// and the webview draws over the same window. Reporting it as the root webview window, with no
/// layer backing and no pointer transparency, is what it is, so composition validation rejects the
/// target loudly. Reporting `LinuxChildWindow` capabilities here would be a fabrication that
/// bypasses that check and renders the terminal over the whole window instead.
pub const fn parent_window_surface_descriptor() -> PlatformCompositorDescriptor {
    PlatformCompositorDescriptor {
        target_kind: CompositorTargetKind::RootWebviewWindow,
        pointer_transparent: false,
        layer_backed: false,
    }
}

/// Why no isolated child surface exists, so a target left with only the whole parent window names
/// the real cause behind its composition failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinuxChildSurfaceAbsence {
    /// The `FERRYX_DISABLE_WAYLAND_SUBSURFACE=1` escape hatch disabled the subsurface, leaving only
    /// the whole parent window.
    WaylandSubsurfaceDisabledByEnv,
    /// The compositor does not advertise `wl_subcompositor` (or refused the subsurface), so no
    /// clipping-isolated child surface can exist.
    WaylandSubcompositorUnavailable,
    /// `XCreateSimpleWindow` on the parent window did not produce an X11 child window.
    X11ChildWindowUnavailable,
    /// The Tauri window/display handle pair cannot host an isolated child surface.
    UnsupportedHandlePair,
}

impl LinuxChildSurfaceAbsence {
    /// The cause to report, and what it takes to get a surface that can sit at the pane.
    pub const fn reason(self) -> &'static str {
        match self {
            Self::WaylandSubsurfaceDisabledByEnv => {
                "FERRYX_DISABLE_WAYLAND_SUBSURFACE=1 disabled the Wayland subsurface, so the native terminal has no surface to place at its pane; unset it to attach a wl_subsurface"
            }
            Self::WaylandSubcompositorUnavailable => {
                "the Wayland compositor does not advertise wl_subcompositor, so the native terminal has no surface to place at its pane"
            }
            Self::X11ChildWindowUnavailable => {
                "no X11 child window could be created on the parent window, so the native terminal has no surface to place at its pane"
            }
            Self::UnsupportedHandlePair => {
                "the Tauri window/display handle pair cannot host an isolated child surface, so the native terminal has no surface to place at its pane"
            }
        }
    }
}

/// The parent window's client-area origin, in logical pixels.
///
/// A child window or `wl_subsurface` is parented to the GTK toplevel, whose origin can sit above
/// the WebView that DOM viewport coordinates are measured from. Adding this offset to a viewport
/// position keeps the surface aligned with the pane; it is the Linux counterpart of the
/// `ScreenToClient` correction the Windows path applies to pointer coordinates
/// (`platform/windows_focus.rs`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ClientAreaOrigin {
    x: i32,
    y: i32,
}

impl ClientAreaOrigin {
    pub const fn from_xy(x: i32, y: i32) -> Self {
        Self { x, y }
    }

    pub fn pack(self) -> u64 {
        ((self.x as u32 as u64) << 32) | (self.y as u32 as u64)
    }

    pub fn unpack(bits: u64) -> Self {
        Self {
            x: (bits >> 32) as u32 as i32,
            y: bits as u32 as i32,
        }
    }

    /// Derives the offset from the parent window's frame origin and its client-area origin.
    ///
    /// Both positions are reported in screen coordinates by the same window, so their difference
    /// is the decoration band above the client area. A platform that reports no frame origin
    /// (Wayland exposes no global window coordinates), an absent band, or a nonsensical scale
    /// factor yields no offset rather than shifting the surface upward.
    pub fn from_window_positions(
        frame_origin_y: Option<i32>,
        client_origin_y: Option<i32>,
        scale_factor: f64,
    ) -> Self {
        let (Some(frame_y), Some(client_y)) = (frame_origin_y, client_origin_y) else {
            return Self::default();
        };
        if !scale_factor.is_finite() || scale_factor <= 0.0 {
            return Self::default();
        }
        let band_px = client_y.saturating_sub(frame_y);
        if band_px <= 0 {
            return Self::default();
        }
        Self {
            x: 0,
            y: (band_px as f64 / scale_factor).round() as i32,
        }
    }

    /// Applies the horizontal offset to a viewport x coordinate expressed in DOM coordinates.
    #[inline]
    pub const fn apply_x(self, dom_x: i32) -> i32 {
        dom_x.saturating_add(self.x)
    }

    /// Applies the vertical offset to a viewport y coordinate expressed in DOM coordinates.
    #[inline]
    pub const fn apply(self, dom_y: i32) -> i32 {
        dom_y.saturating_add(self.y)
    }
}

thread_local! {
    static WAYLAND_ORIGIN_HANDLERS: std::cell::RefCell<
        std::collections::HashMap<
            u64,
            (
                gtk::glib::WeakRef<gtk::ApplicationWindow>,
                gtk::glib::SignalHandlerId,
            ),
        >,
    > = std::cell::RefCell::new(std::collections::HashMap::new());
}

static NEXT_WAYLAND_ORIGIN_TOKEN: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(1);

fn disconnect_wayland_origin_token(token: u64) {
    use gtk::prelude::*;
    if !gtk::is_initialized_main_thread() {
        return;
    }
    let entry = WAYLAND_ORIGIN_HANDLERS.with(|map| map.borrow_mut().remove(&token));
    if let Some((weak_win, handler_id)) = entry {
        if let Some(win) = weak_win.upgrade() {
            win.disconnect(handler_id);
        }
    }
}

/// Computes the GTK3 client-area origin `(x, y)` inside the toplevel window's surface, accounting
/// for Wayland client-side decorations (CSD drop-shadow margins and HeaderBar).
fn wayland_gtk_client_area_origin<R: Runtime>(
    window: &Window<R>,
    live_origin: &Arc<std::sync::atomic::AtomicU64>,
) -> Option<Box<dyn FnOnce() + Send>> {
    use gtk::prelude::*;
    if !gtk::is_initialized_main_thread() {
        return None;
    }
    let Ok(gtk_window) = window.gtk_window() else {
        return None;
    };
    let read_origin = |win: &gtk::ApplicationWindow| -> ClientAreaOrigin {
        win.child()
            .and_then(|child| child.translate_coordinates(win, 0, 0))
            .map(|(x, y)| ClientAreaOrigin::from_xy(x.max(0), y.max(0)))
            .unwrap_or_default()
    };
    let initial = read_origin(&gtk_window);
    live_origin.store(initial.pack(), std::sync::atomic::Ordering::Relaxed);
    let slot = Arc::clone(live_origin);
    let handler_id = gtk_window.connect_size_allocate(move |win, _alloc| {
        let updated = read_origin(win);
        slot.store(updated.pack(), std::sync::atomic::Ordering::Relaxed);
    });
    let token = NEXT_WAYLAND_ORIGIN_TOKEN.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    WAYLAND_ORIGIN_HANDLERS.with(|map| {
        map.borrow_mut()
            .insert(token, (gtk_window.downgrade(), handler_id));
    });
    let win_for_drop = window.clone();
    Some(Box::new(move || {
        if gtk::is_initialized_main_thread() {
            disconnect_wayland_origin_token(token);
        } else {
            let _ = win_for_drop.run_on_main_thread(move || {
                disconnect_wayland_origin_token(token);
            });
        }
    }))
}

/// Linux native child compositor target.
pub struct LinuxCompositorTarget {
    handle: Arc<NativeChildViewHandle>,
    child: Option<LinuxChild>,
    child_absence: Option<LinuxChildSurfaceAbsence>,
    client_area_origin: ClientAreaOrigin,
    live_wayland_origin: Arc<std::sync::atomic::AtomicU64>,
    disconnect_wayland_origin: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    visibility: Mutex<ChildSurfaceVisibility>,
    geometry_latch: GeometryLatch,
    wayland_geometry_latch: GeometryLatch<(WaylandSubsurfaceGeometry, i32, i32, i32, i32)>,
}

// SAFETY: `LinuxCompositorTarget` contains thread-safe handles.
unsafe impl Send for LinuxCompositorTarget {}
unsafe impl Sync for LinuxCompositorTarget {}

impl LinuxCompositorTarget {
    /// Creates a compositor target for the given Tauri window.
    pub fn new<R: Runtime>(window: &Window<R>) -> Result<Self, NativeTerminalError> {
        // A window that was never shown has no handle yet, and creating one early leaves the page
        // undrawn once it is shown. The pane sends its first bounds again until this succeeds.
        let window_handle = window.window_handle().map_err(|e| {
            NativeTerminalError::GpuPipelineError(format!("Failed to get window handle: {e}"))
        })?;
        let display_handle = window.display_handle().map_err(|e| {
            NativeTerminalError::GpuPipelineError(format!("Failed to get display handle: {e}"))
        })?;

        let window_inner = match window_handle.as_raw() {
            RawWindowHandle::Xlib(h) => LinuxWindowHandleInner::Xlib {
                window: h.window,
                visual_id: h.visual_id,
            },
            RawWindowHandle::Wayland(h) => LinuxWindowHandleInner::Wayland { surface: h.surface },
            // tao's Linux backend produces Xlib or Wayland handles only, so an XCB window cannot
            // reach this arm; a future tao that switches must be converted deliberately instead
            // of degrading into the parent-window path.
            other => {
                return Err(NativeTerminalError::GpuPipelineError(format!(
                    "Unsupported window handle type on Linux: {other:?}"
                )));
            }
        };

        let display_inner = match display_handle.as_raw() {
            RawDisplayHandle::Xlib(d) => LinuxDisplayHandleInner::Xlib {
                display: d.display,
                screen: d.screen,
            },
            RawDisplayHandle::Wayland(d) => LinuxDisplayHandleInner::Wayland { display: d.display },
            other => {
                return Err(NativeTerminalError::GpuPipelineError(format!(
                    "Unsupported display handle type on Linux: {other:?}"
                )));
            }
        };

        let mut child_absence = None;
        let mut client_area_origin = ClientAreaOrigin::default();
        let live_wayland_origin = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let mut disconnect_wayland_origin: Option<Box<dyn FnOnce() + Send>> = None;
        let child = match (&window_inner, &display_inner) {
            (
                LinuxWindowHandleInner::Xlib { window: parent, .. },
                LinuxDisplayHandleInner::Xlib { display, .. },
            ) => {
                let child = display
                    .and_then(|display| X11Child::create(display.as_ptr(), *parent))
                    .map(LinuxChild::X11);
                if child.is_none() {
                    child_absence = Some(LinuxChildSurfaceAbsence::X11ChildWindowUnavailable);
                } else if let Some(display) = display {
                    client_area_origin = x11_client_area_origin(window, display.as_ptr(), *parent);
                }
                child
            }
            (
                LinuxWindowHandleInner::Wayland { surface },
                LinuxDisplayHandleInner::Wayland { display },
            ) => {
                if std::env::var_os("FERRYX_DISABLE_WAYLAND_SUBSURFACE").is_some() {
                    child_absence = Some(LinuxChildSurfaceAbsence::WaylandSubsurfaceDisabledByEnv);
                    None
                } else {
                    let commit_win = window.clone();
                    let commit_parent: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
                        use gtk::prelude::WidgetExt as _;
                        let target = commit_win.clone();
                        let _ = commit_win.run_on_main_thread(move || {
                            if let Ok(gtk_win) = target.gtk_window() {
                                gtk_win.queue_draw();
                            }
                        });
                    });
                    match WaylandChild::create(display.as_ptr(), *surface, Some(commit_parent)) {
                        Some(child) => {
                            disconnect_wayland_origin =
                                wayland_gtk_client_area_origin(window, &live_wayland_origin);
                            Some(LinuxChild::Wayland(child))
                        }
                        None => {
                            child_absence =
                                Some(LinuxChildSurfaceAbsence::WaylandSubcompositorUnavailable);
                            None
                        }
                    }
                }
            }
            _ => {
                child_absence = Some(LinuxChildSurfaceAbsence::UnsupportedHandlePair);
                None
            }
        };

        let window_inner = match (&child, window_inner) {
            (Some(LinuxChild::X11(child)), LinuxWindowHandleInner::Xlib { visual_id, .. }) => {
                LinuxWindowHandleInner::Xlib {
                    window: child.window,
                    visual_id,
                }
            }
            (Some(LinuxChild::Wayland(child)), LinuxWindowHandleInner::Wayland { .. }) => {
                LinuxWindowHandleInner::Wayland {
                    surface: child.surface(),
                }
            }
            (_, window_inner) => window_inner,
        };

        let handle = Arc::new(NativeChildViewHandle {
            window_inner,
            display_inner,
        });

        if let Some(absence) = child_absence {
            // With no isolated child there is no surface that can be placed at the pane, so
            // composition rejects this target. Report the real cause loudly here, because the
            // descriptor must not claim child capabilities to get past that check.
            tracing::error!(
                reason = absence.reason(),
                "Linux native terminal has no isolated child surface to place at its pane"
            );
        }

        Ok(Self {
            handle,
            child,
            child_absence,
            client_area_origin,
            live_wayland_origin,
            disconnect_wayland_origin: Mutex::new(disconnect_wayland_origin),
            visibility: Mutex::new(ChildSurfaceVisibility::default()),
            geometry_latch: GeometryLatch::default(),
            wayland_geometry_latch: GeometryLatch::default(),
        })
    }

    /// Returns the raw-window-handle target for wgpu surface creation.
    pub fn surface_target(&self) -> Arc<NativeChildViewHandle> {
        Arc::clone(&self.handle)
    }

    /// Reports the capabilities of the surface wgpu actually renders into.
    ///
    /// With an isolated child -- an X11 child window or a Wayland subsurface, both created with an
    /// empty input region -- that child is the surface, so child-surface capabilities are reported.
    /// With no child, the whole parent GTK window is the surface: it is neither clipped to the pane
    /// nor pointer-transparent, so the parent-window descriptor is reported and composition
    /// validation fails. The cause is named through [`Self::child_surface_absence`] and the
    /// construction-time error.
    pub fn descriptor(&self) -> PlatformCompositorDescriptor {
        if self.child.is_some() {
            child_surface_descriptor()
        } else {
            parent_window_surface_descriptor()
        }
    }

    /// Names why no isolated child surface exists, for callers reporting the degradation.
    pub fn child_surface_absence(&self) -> Option<LinuxChildSurfaceAbsence> {
        self.child_absence
    }

    pub fn uses_wayland_subsurface(&self) -> bool {
        matches!(self.child, Some(LinuxChild::Wayland(_)))
    }

    pub fn update_viewport(&self, bounds: Option<LogicalBounds>) {
        let Some(child) = self.child.as_ref() else {
            return;
        };
        let Some(bounds) = bounds.as_ref() else {
            self.hide(child);
            return;
        };
        match child {
            LinuxChild::X11(child) => {
                let Some(geometry) = ChildSurfaceGeometry::from_logical_bounds(bounds) else {
                    return;
                };
                // Identical bounds must not reach X11: every frame re-sends the pane rectangle,
                // so without this each frame is an XMoveResizeWindow round trip to no effect.
                if !self.geometry_latch.needs_apply(geometry) {
                    return;
                }
                // The child is parented to the window we were handed, which is not necessarily
                // the client area the DOM viewport coordinates are measured from.
                let y = self.client_area_origin.apply(geometry.y);
                // SAFETY: the child window and display belong to this target and stay valid
                // until drop.
                unsafe {
                    XMoveResizeWindow(
                        child.display,
                        child.window,
                        geometry.x,
                        y,
                        geometry.width,
                        geometry.height,
                    );
                    XRaiseWindow(child.display, child.window);
                    XFlush(child.display);
                }
            }
            LinuxChild::Wayland(child) => {
                let Some(geometry) = WaylandSubsurfaceGeometry::from_logical_bounds(bounds) else {
                    return;
                };
                let origin = ClientAreaOrigin::unpack(
                    self.live_wayland_origin
                        .load(std::sync::atomic::Ordering::Relaxed),
                );
                let applied_x = origin.apply_x(geometry.position_x);
                let applied_y = origin.apply(geometry.position_y);
                let scale_u32 = geometry.buffer_scale.max(1) as u32;
                let logical_w = ((geometry.physical_width / scale_u32) as i32).max(1);
                let logical_h = ((geometry.physical_height / scale_u32) as i32).max(1);
                // Identical geometry must not reach the compositor: a repeated
                // wl_subsurface.set_position plus commit is a per-frame relayout for a
                // subsurface that is already exactly where it belongs.
                if !self
                    .wayland_geometry_latch
                    .needs_apply((geometry, applied_x, applied_y, logical_w, logical_h))
                {
                    return;
                }
                child.set_geometry(
                    applied_x,
                    applied_y,
                    logical_w,
                    logical_h,
                    geometry.buffer_scale,
                );
            }
        }
    }

    fn hide(&self, child: &LinuxChild) {
        let Ok(mut visibility) = self.visibility.lock() else {
            return;
        };
        if !visibility.is_visible() {
            return;
        }
        match child {
            LinuxChild::X11(child) => {
                // SAFETY: the child window and display belong to this target and stay valid
                // until drop.
                unsafe {
                    XUnmapWindow(child.display, child.window);
                    XFlush(child.display);
                }
            }
            LinuxChild::Wayland(child) => child.hide(),
        }
        // Back to the created state, so the next presented frame maps the child again.
        *visibility = ChildSurfaceVisibility::default();
    }

    /// Sets what to do when the server shows an X11 child again, see [`redraw_exposed_child`]. Has to
    /// be called before `reveal`, and does nothing outside the GTK main thread.
    pub fn on_exposed(&self, redraw: impl FnOnce() -> ExposedHandler) {
        let Some(LinuxChild::X11(child)) = self.child.as_ref() else {
            return;
        };
        if !gtk::is_initialized_main_thread() {
            return;
        }
        let redraw = redraw();
        let replaced = {
            let Ok(mut exposures) = EXPOSURES.lock() else {
                return;
            };
            match exposures.get_mut(&child.window) {
                Some(exposure) => Ok(std::mem::replace(&mut exposure.redraw, redraw)),
                None => Err(redraw),
            }
        };
        // The previous handler is dropped here, after the lock is released.
        if let Err(redraw) = replaced {
            watch_exposed_child(child, redraw);
        }
    }

    /// Returns true when this call put an X11 child on screen: X11 keeps no pixels for an unmapped
    /// window, so the frame presented before the map is lost and another one has to be drawn. A
    /// child mapped inside a window that is itself hidden returns false; it has to be drawn once
    /// that window is shown, which `on_exposed` reports. Without `on_exposed` the child is mapped and
    /// nothing is asked of the server or of GDK: such a target may belong to any thread.
    pub fn reveal(&self) -> bool {
        let Some(child) = self.child.as_ref() else {
            return false;
        };
        let Ok(mut visibility) = self.visibility.lock() else {
            return false;
        };
        if !visibility.should_map_on_present() {
            return false;
        }
        let on_screen = match child {
            LinuxChild::X11(child) => {
                // SAFETY: the child window and display belong to this target and stay valid
                // until drop.
                unsafe {
                    XMapWindow(child.display, child.window);
                    XRaiseWindow(child.display, child.window);
                    XFlush(child.display);
                }
                let mut exposures = EXPOSURES.lock().ok();
                match exposures
                    .as_mut()
                    .and_then(|exposures| exposures.get_mut(&child.window))
                {
                    Some(exposure) => {
                        // Waits until the server has mapped the window. A flush orders the map
                        // before the next frame only for a driver that presents on this same
                        // connection.
                        let on_screen = child.is_viewable();
                        if on_screen {
                            // SAFETY: a watched child is revealed on the GTK main thread, and GDK's
                            // display lives as long as the process. The sync is itself the next
                            // request, so any later event has at least its number.
                            unsafe {
                                exposure.covered_before = XNextRequest(exposure.gdk_display);
                                XSync(exposure.gdk_display, 0);
                            }
                        }
                        on_screen
                    }
                    None => false,
                }
            }
            // A subsurface has no map call: it becomes visible once a buffer is committed, and
            // wgpu has already attached one by the time `reveal` runs.
            LinuxChild::Wayland(child) => {
                child.commit();
                false
            }
        };
        visibility.mark_presented();
        on_screen
    }
}

impl Drop for LinuxCompositorTarget {
    fn drop(&mut self) {
        if let Ok(mut disconnect) = self.disconnect_wayland_origin.lock() {
            if let Some(cleanup) = disconnect.take() {
                cleanup();
            }
        }
        if let Ok(mut visibility) = self.visibility.lock() {
            visibility.mark_detached();
        }
    }
}

/// Resolves the X11 client-area origin for a child parented to `parent`.
///
/// The child window is created inside the window handle tao handed us. A window-manager frame is
/// a direct child of the root window and its origin sits above the client area the WebView draws
/// in, so the band between the frame origin and the client origin belongs to every DOM viewport
/// position. A client window the window manager has reparented into such a frame is itself the
/// client area, where no correction applies.
fn x11_client_area_origin<R: Runtime>(
    window: &Window<R>,
    display: *mut c_void,
    parent: c_ulong,
) -> ClientAreaOrigin {
    if !x11_window_is_root_child(display, parent) {
        return ClientAreaOrigin::default();
    }
    ClientAreaOrigin::from_window_positions(
        window.outer_position().ok().map(|position| position.y),
        window.inner_position().ok().map(|position| position.y),
        window.scale_factor().unwrap_or(1.0),
    )
}

/// Returns true when `window` is a direct child of the root window, which is what a
/// window-manager frame is; a reparented client window sits under its frame instead.
fn x11_window_is_root_child(display: *mut c_void, window: c_ulong) -> bool {
    if display.is_null() || window == 0 {
        return false;
    }
    let mut root: c_ulong = 0;
    let mut parent: c_ulong = 0;
    let mut children: *mut c_ulong = std::ptr::null_mut();
    let mut child_count: c_uint = 0;
    // SAFETY: `display` is the live Xlib connection owned by GTK and `window` came from that
    // connection, so both stay valid for the duration of this call.
    let queried = unsafe {
        XQueryTree(
            display,
            window,
            &mut root,
            &mut parent,
            &mut children,
            &mut child_count,
        )
    };
    if !children.is_null() {
        // SAFETY: XQueryTree returns an Xlib-allocated child array the caller must release.
        unsafe { XFree(children as *mut c_void) };
    }
    queried != 0 && root != 0 && parent == root
}

#[cfg(test)]
mod tests {
    use super::*;

    unsafe extern "C" {
        fn XOpenDisplay(name: *const std::ffi::c_char) -> *mut c_void;
        fn XCloseDisplay(display: *mut c_void) -> c_int;
        fn XDefaultRootWindow(display: *mut c_void) -> c_ulong;
    }

    #[link(name = "glib-2.0")]
    unsafe extern "C" {
        fn g_main_context_iteration(context: *mut c_void, may_block: c_int) -> c_int;
        fn g_timeout_add(
            interval_ms: c_uint,
            function: Option<unsafe extern "C" fn(*mut c_void) -> c_int>,
            data: *mut c_void,
        ) -> c_uint;
        fn g_source_remove(tag: c_uint) -> c_int;
    }

    fn target_of(child: X11Child) -> LinuxCompositorTarget {
        LinuxCompositorTarget {
            handle: Arc::new(NativeChildViewHandle {
                window_inner: LinuxWindowHandleInner::Xlib {
                    window: child.window,
                    visual_id: 0,
                },
                display_inner: LinuxDisplayHandleInner::Xlib {
                    display: NonNull::new(child.display),
                    screen: 0,
                },
            }),
            child: Some(LinuxChild::X11(child)),
            child_absence: None,
            client_area_origin: ClientAreaOrigin::default(),
            live_wayland_origin: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            disconnect_wayland_origin: Mutex::new(None),
            visibility: Mutex::new(ChildSurfaceVisibility::default()),
            geometry_latch: GeometryLatch::default(),
            wayland_geometry_latch: GeometryLatch::default(),
        }
    }

    #[test]
    #[ignore = "needs an X server; run under xvfb-run with --ignored"]
    fn an_x11_child_is_redrawn_when_the_window_around_it_is_shown() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        static LATE: AtomicBool = AtomicBool::new(false);
        unsafe extern "C" fn late(_data: *mut c_void) -> c_int {
            LATE.store(true, Ordering::SeqCst);
            0
        }
        // Runs the GTK main loop until the condition holds; the timer only ends a wait that failed.
        let run_until = |what: &str, done: &dyn Fn() -> bool| {
            // SAFETY: this thread owns the GTK main context, and the callback is static.
            let timer = unsafe { g_timeout_add(10_000, Some(late), std::ptr::null_mut()) };
            while !done() {
                assert!(!LATE.load(Ordering::SeqCst), "timed out: {what}");
                unsafe { g_main_context_iteration(std::ptr::null_mut(), 1) };
            }
            unsafe { g_source_remove(timer) };
        };
        // Handles what has already arrived.
        let run_pending = || {
            // SAFETY: as above.
            while unsafe { g_main_context_iteration(std::ptr::null_mut(), 0) } != 0 {}
        };

        let app = tauri::Builder::<tauri::Wry>::default()
            .any_thread()
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .unwrap();
        let window = tauri::window::WindowBuilder::new(&app, "main")
            .visible(false)
            .build()
            .unwrap();
        assert!(
            LinuxCompositorTarget::new(&window).is_err(),
            "a window that was never shown, as when panes are restored at the start"
        );
        assert!(
            window.window_handle().is_err(),
            "GTK must create the X window with its first show, or the page stays undrawn"
        );
        window.show().unwrap();
        run_until("the window to be shown", &|| {
            window.is_visible().unwrap() && window.window_handle().is_ok()
        });
        window.hide().unwrap();
        run_until("the window to be hidden", &|| !window.is_visible().unwrap());
        // SAFETY: GDK's display is open; the server has the window hidden after this.
        unsafe { XSync(gdk_x11_get_default_xdisplay(), 0) };
        let target = LinuxCompositorTarget::new(&window).unwrap();
        let Some(LinuxChild::X11(child)) = &target.child else {
            panic!("the test needs GDK_BACKEND=x11");
        };
        let watched = || EXPOSURES.lock().unwrap().contains_key(&child.window);
        assert!(
            !watched(),
            "a target alone, as the viewer has, is not watched"
        );
        let redraws = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&redraws);
        target.on_exposed(|| {
            Arc::new(move || {
                counted.fetch_add(1, Ordering::SeqCst);
            })
        });
        assert!(watched());
        let redrawn = || redraws.load(Ordering::SeqCst);
        let bounds = Some(LogicalBounds {
            x: 0.0,
            y: 0.0,
            width: 100.0,
            height: 100.0,
            scale_factor: 1.0,
        });

        target.update_viewport(bounds);
        assert!(!target.reveal(), "nothing is on screen in a hidden window");
        run_pending();
        assert_eq!(redrawn(), 0);
        for shown in 1..=2 {
            window.show().unwrap();
            run_until("a redraw after the window was shown", &|| {
                redrawn() >= shown
            });
            run_pending();
            assert_eq!(redrawn(), shown, "one redraw each time the window is shown");
            if shown == 1 {
                window.hide().unwrap();
                run_until("the window to be hidden", &|| !child.is_viewable());
            }
        }

        target.update_viewport(None);
        target.update_viewport(bounds);
        assert!(target.reveal());
        run_pending();
        assert_eq!(redrawn(), 2, "the caller of reveal already draws this one");

        // GDK would end the process on an X error caused by the destroyed child.
        drop(target);
        window.hide().unwrap();
        run_until("the window to be hidden", &|| !window.is_visible().unwrap());
        run_pending();
        // SAFETY: GDK's display is open; the sync delivers any error that is still on its way.
        unsafe { XSync(gdk_x11_get_default_xdisplay(), 0) };
    }

    #[test]
    #[ignore = "needs an X server; run under xvfb-run with --ignored"]
    fn an_x11_child_without_bounds_is_off_screen_until_the_next_frame() {
        // SAFETY: a private connection, closed at the end after everything made on it.
        let display = unsafe { XOpenDisplay(std::ptr::null()) };
        assert!(!display.is_null(), "no X server");
        let parent = X11Child::create(display, unsafe { XDefaultRootWindow(display) }).unwrap();
        // SAFETY: the parent was just created on this connection.
        unsafe { XMapWindow(display, parent.window) };
        let child = X11Child::create(display, parent.window).unwrap();
        let target = target_of(child);
        let on_screen = || match &target.child {
            Some(LinuxChild::X11(child)) => child.is_viewable(),
            _ => unreachable!("the target has an X11 child"),
        };
        let bounds = Some(LogicalBounds {
            x: 0.0,
            y: 0.0,
            width: 1.0,
            height: 1.0,
            scale_factor: 1.0,
        });

        // This thread is not GTK's, like the one the remote desktop viewer presents from.
        target.on_exposed(|| unreachable!("GDK must not be used from this thread"));
        target.update_viewport(bounds);
        assert!(!on_screen(), "nothing was presented yet");
        assert!(!target.reveal(), "an unwatched child is only mapped");
        assert!(on_screen());
        target.update_viewport(None);
        assert!(!on_screen());

        // Stands for a child watched on the GTK main thread; the private connection takes GDK's part.
        let Some(LinuxChild::X11(child)) = &target.child else {
            unreachable!("the target has an X11 child");
        };
        EXPOSURES.lock().unwrap().insert(
            child.window,
            Exposure {
                gdk_display: display,
                covered_before: 0,
                redraw: Arc::new(|| {}),
            },
        );
        target.update_viewport(bounds);
        assert!(target.reveal(), "the map loses the frame before it");
        assert!(on_screen());
        assert!(!target.reveal(), "a mapped window keeps its frames");
        target.update_viewport(None);
        assert!(
            !on_screen(),
            "a window without bounds must not cover a menu"
        );
        target.update_viewport(bounds);
        assert!(!on_screen(), "bounds alone must not show an old picture");
        assert!(target.reveal(), "a window shown again is mapped again");
        assert!(on_screen());

        drop(target);
        drop(parent);
        // SAFETY: nothing uses the connection any more.
        unsafe { XCloseDisplay(display) };
    }

    #[test]
    fn frame_band_becomes_the_client_area_origin_in_logical_pixels() {
        // A 28 physical-pixel decoration band on a 2x output is 14 logical pixels.
        let origin = ClientAreaOrigin::from_window_positions(Some(100), Some(128), 2.0);
        assert_eq!(origin.apply(0), 14);
    }

    #[test]
    fn client_origin_at_or_above_the_frame_origin_adds_no_offset() {
        let same_origin = ClientAreaOrigin::from_window_positions(Some(100), Some(100), 1.0);
        assert_eq!(same_origin.apply(40), 40);
        let above_frame = ClientAreaOrigin::from_window_positions(Some(100), Some(96), 1.0);
        assert_eq!(above_frame.apply(40), 40);
    }

    #[test]
    fn platforms_without_window_positions_keep_dom_coordinates() {
        // Wayland exposes no global window origin, so the toplevel surface origin is the client
        // origin and DOM coordinates pass through unchanged.
        let wayland = ClientAreaOrigin::from_window_positions(None, None, 1.0);
        assert_eq!(wayland.apply(37), 37);
        let nonsensical_scale = ClientAreaOrigin::from_window_positions(Some(0), Some(28), 0.0);
        assert_eq!(nonsensical_scale.apply(37), 37);
    }

    #[test]
    fn offset_application_saturates_instead_of_wrapping() {
        let origin = ClientAreaOrigin::from_window_positions(Some(0), Some(1), 1.0);
        assert_eq!(origin.apply(i32::MAX), i32::MAX);
    }

    #[test]
    fn parent_window_surface_descriptor_claims_no_child_surface_capabilities() {
        let descriptor = parent_window_surface_descriptor();
        assert_eq!(
            descriptor.target_kind,
            CompositorTargetKind::RootWebviewWindow,
            "with no isolated child the only surface is the whole parent window"
        );
        assert!(
            !descriptor.layer_backed,
            "the whole parent window is not layer-backed, so the no-child descriptor must not claim it"
        );
        assert!(
            !descriptor.pointer_transparent,
            "the whole parent window is not pointer-transparent, so the no-child descriptor must not claim it"
        );
        let err = descriptor.validate_desktop_composition().expect_err(
            "a target with no surface to place at the pane must fail composition loudly",
        );
        assert!(
            matches!(&err, NativeTerminalError::GpuPipelineError(msg) if msg.contains("Root WebviewWindow")),
            "Expected the whole-window rejection, got: {err:?}"
        );
    }

    #[test]
    fn child_surface_descriptor_reports_the_isolated_child() {
        let descriptor = child_surface_descriptor();
        assert_eq!(
            descriptor.target_kind,
            CompositorTargetKind::LinuxChildWindow
        );
        assert!(descriptor.layer_backed);
        assert!(descriptor.pointer_transparent);
        assert!(descriptor.validate_desktop_composition().is_ok());
    }
}
