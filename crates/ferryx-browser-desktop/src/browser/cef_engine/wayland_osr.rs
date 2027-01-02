//! Shows off-screen Chromium tabs on a native Wayland Ferryx window.
//!
//! The engine paints each tab into a shared-memory file (see the protocol's `osr` module);
//! this module puts that memory on screen with no copy in Ferryx: the file becomes a `wl_shm`
//! pool whose slots are `wl_buffer`s, attached to a `wl_subsurface` of the window over the
//! tab's pane. The compositor reads the engine's pages directly. A `wp_viewport` maps the
//! frame (device pixels) onto the pane (logical pixels), so fractional scales stay sharp.
//!
//! Like the native terminal's child surface (`native_terminal/platform/wayland_child.rs`), all
//! objects live on a private event queue of GTK's `wl_display`, so GTK's own dispatch never
//! sees their events, and the subsurface has an empty input region: pointer and keyboard input
//! keeps going to the webview, whose pane element forwards it to the engine. One dispatcher
//! thread runs that queue and hands released slots back to the engine.
//!
//! Safety invariants:
//! 1. Every proxy is created and destroyed under [`STATE`], and destroyed exactly once.
//! 2. Buffer release callbacks never dereference their user data: it is a key into
//!    [`BUFFER_TAGS`], so a release racing a buffer's destruction finds nothing.
//! 3. The globals and the private queue live for the process (the dispatcher thread blocks on
//!    the queue forever), so no proxy outlives its queue.

use crate::browser::LogicalRect;
use parking_lot::Mutex;
use std::collections::HashMap;
use std::ffi::{c_char, c_int, c_uint, c_void, CStr};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::LazyLock;

/// Why a native Wayland session cannot show off-screen Chromium tabs. The installed engine is
/// then reported inactive with [`super::WAYLAND_REASON`] and this as its detail.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OffscreenUnavailable {
    /// `FERRYX_DISABLE_BROWSER_OSR=1` turned it off.
    DisabledByEnv,
    /// The window has no Wayland surface or display handle.
    NoWaylandSurface,
    /// The compositor does not offer `wl_subcompositor`.
    NoSubcompositor,
    /// The compositor does not offer `wl_shm`.
    NoShm,
    /// The compositor does not offer `wp_viewporter`, which maps a frame onto a pane at any
    /// scale.
    NoViewporter,
    /// The installed engine predates off-screen tabs (older than `156.2.0-ferryx.3`).
    EngineTooOld,
}

impl OffscreenUnavailable {
    /// The token Settings and logs carry.
    pub const fn token(self) -> &'static str {
        match self {
            Self::DisabledByEnv => "osr-disabled",
            Self::NoWaylandSurface => "no-wayland-surface",
            Self::NoSubcompositor => "no-wl-subcompositor",
            Self::NoShm => "no-wl-shm",
            Self::NoViewporter => "no-wp-viewporter",
            Self::EngineTooOld => "engine-too-old",
        }
    }
}

/// The environment switch that keeps Chromium tabs off a Wayland window (system webview).
pub const DISABLE_ENV: &str = "FERRYX_DISABLE_BROWSER_OSR";

#[repr(C)]
struct WlMessage {
    name: *const c_char,
    signature: *const c_char,
    types: *const *const WlInterface,
}

#[repr(C)]
struct WlInterface {
    name: *const c_char,
    version: c_int,
    method_count: c_int,
    methods: *const WlMessage,
    event_count: c_int,
    events: *const WlMessage,
}

#[repr(C)]
struct WlRegistryListener {
    global: unsafe extern "C" fn(*mut c_void, *mut c_void, c_uint, *const c_char, c_uint),
    global_remove: unsafe extern "C" fn(*mut c_void, *mut c_void, c_uint),
}

#[repr(C)]
struct WlBufferListener {
    release: unsafe extern "C" fn(*mut c_void, *mut c_void),
}

#[link(name = "wayland-client")]
unsafe extern "C" {
    static wl_compositor_interface: WlInterface;
    static wl_subcompositor_interface: WlInterface;
    static wl_registry_interface: WlInterface;
    static wl_surface_interface: WlInterface;
    static wl_subsurface_interface: WlInterface;
    static wl_region_interface: WlInterface;
    static wl_shm_interface: WlInterface;
    static wl_shm_pool_interface: WlInterface;
    static wl_buffer_interface: WlInterface;

    fn wl_display_create_queue(display: *mut c_void) -> *mut c_void;
    fn wl_display_roundtrip_queue(display: *mut c_void, queue: *mut c_void) -> c_int;
    fn wl_display_dispatch_queue(display: *mut c_void, queue: *mut c_void) -> c_int;
    fn wl_display_flush(display: *mut c_void) -> c_int;
    fn wl_proxy_marshal_flags(
        proxy: *mut c_void,
        opcode: u32,
        interface: *const WlInterface,
        version: u32,
        flags: u32,
        ...
    ) -> *mut c_void;
    fn wl_proxy_add_listener(
        proxy: *mut c_void,
        implementation: *mut c_void,
        data: *mut c_void,
    ) -> c_int;
    fn wl_proxy_set_queue(proxy: *mut c_void, queue: *mut c_void);
    fn wl_proxy_get_version(proxy: *mut c_void) -> u32;
    fn wl_proxy_destroy(proxy: *mut c_void);
}

// `wp_viewporter` is a protocol extension, so libwayland-client has no interface tables for it:
// these are what wayland-scanner generates for viewporter.xml (version 1).
#[repr(transparent)]
struct SyncInterface(WlInterface);
// SAFETY: the tables are immutable and only read by libwayland.
unsafe impl Sync for SyncInterface {}
#[repr(transparent)]
struct SyncMessages<const N: usize>([WlMessage; N]);
// SAFETY: as above.
unsafe impl<const N: usize> Sync for SyncMessages<N> {}
#[repr(transparent)]
struct SyncTypes<const N: usize>([*const WlInterface; N]);
// SAFETY: as above.
unsafe impl<const N: usize> Sync for SyncTypes<N> {}

static NO_TYPES: SyncTypes<4> = SyncTypes([std::ptr::null(); 4]);
static GET_VIEWPORT_TYPES: SyncTypes<2> = SyncTypes([&raw const WP_VIEWPORT.0, std::ptr::null()]);
static VIEWPORTER_REQUESTS: SyncMessages<2> = SyncMessages([
    WlMessage {
        name: c"destroy".as_ptr(),
        signature: c"".as_ptr(),
        types: NO_TYPES.0.as_ptr(),
    },
    WlMessage {
        name: c"get_viewport".as_ptr(),
        signature: c"no".as_ptr(),
        types: GET_VIEWPORT_TYPES.0.as_ptr(),
    },
]);
static WP_VIEWPORTER: SyncInterface = SyncInterface(WlInterface {
    name: c"wp_viewporter".as_ptr(),
    version: 1,
    method_count: 2,
    methods: VIEWPORTER_REQUESTS.0.as_ptr(),
    event_count: 0,
    events: std::ptr::null(),
});
static VIEWPORT_REQUESTS: SyncMessages<3> = SyncMessages([
    WlMessage {
        name: c"destroy".as_ptr(),
        signature: c"".as_ptr(),
        types: NO_TYPES.0.as_ptr(),
    },
    WlMessage {
        name: c"set_source".as_ptr(),
        signature: c"ffff".as_ptr(),
        types: NO_TYPES.0.as_ptr(),
    },
    WlMessage {
        name: c"set_destination".as_ptr(),
        signature: c"ii".as_ptr(),
        types: NO_TYPES.0.as_ptr(),
    },
]);
static WP_VIEWPORT: SyncInterface = SyncInterface(WlInterface {
    name: c"wp_viewport".as_ptr(),
    version: 1,
    method_count: 3,
    methods: VIEWPORT_REQUESTS.0.as_ptr(),
    event_count: 0,
    events: std::ptr::null(),
});

const WL_DISPLAY_GET_REGISTRY: u32 = 1;
const WL_REGISTRY_BIND: u32 = 0;
const WL_COMPOSITOR_CREATE_SURFACE: u32 = 0;
const WL_COMPOSITOR_CREATE_REGION: u32 = 1;
const WL_SURFACE_DESTROY: u32 = 0;
const WL_SURFACE_ATTACH: u32 = 1;
const WL_SURFACE_DAMAGE: u32 = 2;
const WL_SURFACE_SET_INPUT_REGION: u32 = 5;
const WL_SURFACE_COMMIT: u32 = 6;
const WL_SURFACE_DAMAGE_BUFFER: u32 = 9;
const WL_REGION_DESTROY: u32 = 0;
const WL_SUBCOMPOSITOR_GET_SUBSURFACE: u32 = 1;
const WL_SUBSURFACE_DESTROY: u32 = 0;
const WL_SUBSURFACE_SET_POSITION: u32 = 1;
const WL_SUBSURFACE_SET_DESYNC: u32 = 5;
const WL_SHM_CREATE_POOL: u32 = 0;
const WL_SHM_POOL_CREATE_BUFFER: u32 = 0;
const WL_SHM_POOL_DESTROY: u32 = 1;
const WL_BUFFER_DESTROY: u32 = 0;
const WP_VIEWPORTER_GET_VIEWPORT: u32 = 1;
const WP_VIEWPORT_DESTROY: u32 = 0;
const WP_VIEWPORT_SET_DESTINATION: u32 = 2;
/// `WL_SHM_FORMAT_XRGB8888`: BGRA bytes in memory on a little-endian machine, alpha ignored.
const WL_SHM_FORMAT_XRGB8888: u32 = 1;
const MARSHAL_FLAG_DESTROY: u32 = 1;
const WL_DISPLAY_VERSION: u32 = 1;

/// The globals Ferryx binds on its own queue of GTK's display.
struct Globals {
    display: *mut c_void,
    queue: *mut c_void,
    compositor: *mut c_void,
    subcompositor: *mut c_void,
    shm: *mut c_void,
    viewporter: *mut c_void,
}

#[derive(Default)]
struct Bound {
    queue: *mut c_void,
    compositor: *mut c_void,
    subcompositor: *mut c_void,
    shm: *mut c_void,
    viewporter: *mut c_void,
}

unsafe extern "C" fn handle_global(
    data: *mut c_void,
    registry: *mut c_void,
    name: c_uint,
    interface: *const c_char,
    version: c_uint,
) {
    // SAFETY: `data` is the `Bound` passed to `wl_proxy_add_listener`, alive for the bounded
    // roundtrip that drives this callback.
    let bound = unsafe { &mut *(data as *mut Bound) };
    // SAFETY: the compositor always sends a NUL-terminated interface name.
    let Ok(name_str) = unsafe { CStr::from_ptr(interface) }.to_str() else {
        return;
    };
    // Only the addresses of libwayland's (and our) interface tables are taken.
    let (slot, iface, wanted) = match name_str {
        "wl_compositor" => (&mut bound.compositor, &raw const wl_compositor_interface, 4),
        "wl_subcompositor" => (
            &mut bound.subcompositor,
            &raw const wl_subcompositor_interface,
            1,
        ),
        "wl_shm" => (&mut bound.shm, &raw const wl_shm_interface, 1),
        "wp_viewporter" => (&mut bound.viewporter, &raw const WP_VIEWPORTER.0, 1),
        _ => return,
    };
    if !slot.is_null() {
        return;
    }
    let version = wanted.min(version);
    // SAFETY: binding a global this registry advertised, at a version it announced.
    let proxy = unsafe {
        wl_proxy_marshal_flags(
            registry,
            WL_REGISTRY_BIND,
            iface,
            version,
            0,
            name,
            (*iface).name,
            version,
            std::ptr::null_mut::<c_void>(),
        )
    };
    if !proxy.is_null() {
        // SAFETY: the proxy stays on our private queue, out of GTK's dispatch.
        unsafe { wl_proxy_set_queue(proxy, bound.queue) };
        *slot = proxy;
    }
}

unsafe extern "C" fn handle_global_remove(
    _data: *mut c_void,
    _registry: *mut c_void,
    _name: c_uint,
) {
}

static REGISTRY_LISTENER: WlRegistryListener = WlRegistryListener {
    global: handle_global,
    global_remove: handle_global_remove,
};

/// Binds the globals on a new private queue of `display`.
fn bind(display: *mut c_void) -> Result<Globals, OffscreenUnavailable> {
    // SAFETY: `display` is GTK's live connection; every proxy goes on our queue before any
    // roundtrip, so none of their events reach GTK.
    unsafe {
        let queue = wl_display_create_queue(display);
        if queue.is_null() {
            return Err(OffscreenUnavailable::NoWaylandSurface);
        }
        let registry = wl_proxy_marshal_flags(
            display,
            WL_DISPLAY_GET_REGISTRY,
            &raw const wl_registry_interface,
            WL_DISPLAY_VERSION,
            0,
            std::ptr::null_mut::<c_void>(),
        );
        if registry.is_null() {
            return Err(OffscreenUnavailable::NoWaylandSurface);
        }
        wl_proxy_set_queue(registry, queue);
        let mut bound = Bound {
            queue,
            ..Bound::default()
        };
        wl_proxy_add_listener(
            registry,
            &REGISTRY_LISTENER as *const WlRegistryListener as *mut c_void,
            &mut bound as *mut Bound as *mut c_void,
        );
        let roundtrip = wl_display_roundtrip_queue(display, queue);
        wl_proxy_destroy(registry);
        let missing = if roundtrip < 0 || bound.compositor.is_null() {
            Some(OffscreenUnavailable::NoWaylandSurface)
        } else if bound.subcompositor.is_null() {
            Some(OffscreenUnavailable::NoSubcompositor)
        } else if bound.shm.is_null() {
            Some(OffscreenUnavailable::NoShm)
        } else if bound.viewporter.is_null() {
            Some(OffscreenUnavailable::NoViewporter)
        } else {
            None
        };
        if let Some(missing) = missing {
            // The queue stays (it is tiny); the bound globals go.
            for proxy in [
                bound.compositor,
                bound.subcompositor,
                bound.shm,
                bound.viewporter,
            ] {
                if !proxy.is_null() {
                    wl_proxy_destroy(proxy);
                }
            }
            return Err(missing);
        }
        Ok(Globals {
            display,
            queue,
            compositor: bound.compositor,
            subcompositor: bound.subcompositor,
            shm: bound.shm,
            viewporter: bound.viewporter,
        })
    }
}

/// One tab's shared buffer as `wl_buffer`s.
struct Buffers {
    generation: u32,
    pool: *mut c_void,
    buffers: Vec<*mut c_void>,
    /// Keys of the buffers in [`BUFFER_TAGS`].
    tags: Vec<usize>,
    width: u32,
    height: u32,
}

/// One tab's subsurface over its pane.
struct Presenter {
    parent: *mut c_void,
    surface: *mut c_void,
    subsurface: *mut c_void,
    viewport: *mut c_void,
    buffers: Option<Buffers>,
    visible: bool,
    /// The slot attached last, if any.
    attached: Option<(u32, u32)>,
    /// The pane in logical pixels: x, y, width, height (including CSD origin).
    geometry: Option<(i32, i32, i32, i32)>,
    /// Last logical bounds supplied by `place`, before adding CSD origin.
    logical_bounds: Option<(i32, i32, i32, i32)>,
    /// Live GTK3 CSD client-area origin `(x << 32 | y)` inside the parent `wl_surface`.
    client_area_origin: std::sync::Arc<std::sync::atomic::AtomicU64>,
    /// Schedules a GTK toplevel redraw so `wl_subsurface.set_position` commits on the parent.
    commit_parent: Option<std::sync::Arc<dyn Fn() + Send + Sync>>,
    /// Disconnects the per-presenter GTK `size-allocate` hook on destroy.
    disconnect_csd_hook: Option<Box<dyn FnOnce() + Send>>,
    /// A frame was not shown (hidden, no geometry yet, a new buffer): the next one shown is
    /// damaged everywhere, since the engine's damage is relative to the frame before it.
    full_damage: bool,
}

struct State {
    globals: Option<Result<Globals, OffscreenUnavailable>>,
    presenters: HashMap<String, Presenter>,
    /// Each tab's newest announced frame buffer file (already unlinked), kept so a subsurface
    /// made after the announcement (the tab's first placement, a move to another window) can
    /// show it.
    announced: HashMap<String, Announced>,
}

struct Announced {
    generation: u32,
    layout: ferryx_browser_engine_protocol::osr::BufferLayout,
    file: std::fs::File,
}

// SAFETY: every proxy pointer in here is only used under the `STATE` lock, and libwayland's
// request marshalling is thread-safe.
unsafe impl Send for State {}

static STATE: LazyLock<Mutex<State>> = LazyLock::new(|| {
    Mutex::new(State {
        globals: None,
        presenters: HashMap::new(),
        announced: HashMap::new(),
    })
});

/// What a released `wl_buffer` was: the tab, its buffer generation and the slot.
type BufferTag = (String, u32, u32);

static BUFFER_TAGS: LazyLock<Mutex<HashMap<usize, BufferTag>>> = LazyLock::new(Default::default);
static NEXT_TAG: AtomicUsize = AtomicUsize::new(1);

unsafe extern "C" fn handle_release(data: *mut c_void, _buffer: *mut c_void) {
    let tag = data as usize;
    let found = BUFFER_TAGS.lock().get(&tag).cloned();
    let Some((tab, generation, slot)) = found else {
        return;
    };
    // The compositor is done reading the slot (for wl_shm it keeps its own copy of what is on
    // screen): the engine may paint into it again.
    super::release_offscreen_slot(&tab, generation, slot);
}

static BUFFER_LISTENER: WlBufferListener = WlBufferListener {
    release: handle_release,
};

/// The Wayland display and surface of `window`, when it is a native Wayland window.
fn wayland_handles<R: tauri::Runtime>(
    window: &tauri::Window<R>,
) -> Option<(*mut c_void, *mut c_void)> {
    use raw_window_handle::{HasDisplayHandle, HasWindowHandle, RawDisplayHandle, RawWindowHandle};
    let surface = match window.window_handle().ok()?.as_raw() {
        RawWindowHandle::Wayland(handle) => handle.surface.as_ptr(),
        _ => return None,
    };
    let display = match window.display_handle().ok()?.as_raw() {
        RawDisplayHandle::Wayland(handle) => handle.display.as_ptr(),
        _ => return None,
    };
    Some((display, surface))
}

fn globals_for(state: &mut State, display: *mut c_void) -> Result<&Globals, OffscreenUnavailable> {
    if state.globals.is_none() {
        let bound = bind(display);
        if let Ok(globals) = &bound {
            spawn_dispatcher(globals.display as usize, globals.queue as usize);
        }
        state.globals = Some(bound);
    }
    match state.globals.as_ref() {
        Some(Ok(globals)) => Ok(globals),
        Some(Err(error)) => Err(*error),
        None => Err(OffscreenUnavailable::NoWaylandSurface),
    }
}

fn spawn_dispatcher(display: usize, queue: usize) {
    let spawned = std::thread::Builder::new()
        .name("browser-osr-wayland".into())
        .spawn(move || loop {
            // SAFETY: the display and queue live for the process (invariant 3); libwayland
            // coordinates this reader with GTK's through wl_display_prepare_read.
            if unsafe { wl_display_dispatch_queue(display as *mut c_void, queue as *mut c_void) }
                < 0
            {
                tracing::warn!("the Wayland connection of the off-screen browser tabs failed");
                return;
            }
        });
    if let Err(error) = spawned {
        tracing::warn!(%error, "could not start the off-screen browser dispatcher");
    }
}

/// Whether this session can show off-screen Chromium tabs in `window`: a native Wayland window
/// on a compositor with every global this needs. Binds them on first use.
pub fn support<R: tauri::Runtime>(window: &tauri::Window<R>) -> Result<(), OffscreenUnavailable> {
    super::ensure_wayland_osr_hooks();
    if std::env::var_os(DISABLE_ENV).is_some_and(|value| value == "1") {
        return Err(OffscreenUnavailable::DisabledByEnv);
    }
    let (display, _) = wayland_handles(window).ok_or(OffscreenUnavailable::NoWaylandSurface)?;
    let mut state = STATE.lock();
    globals_for(&mut state, display).map(|_| ())
}

fn create_presenter(globals: &Globals, parent: *mut c_void) -> Option<Presenter> {
    // SAFETY: the globals are bound on our queue; every new proxy goes on it too. Objects are
    // released in reverse order on failure.
    unsafe {
        let surface = wl_proxy_marshal_flags(
            globals.compositor,
            WL_COMPOSITOR_CREATE_SURFACE,
            &raw const wl_surface_interface,
            wl_proxy_get_version(globals.compositor),
            0,
            std::ptr::null_mut::<c_void>(),
        );
        if surface.is_null() {
            return None;
        }
        wl_proxy_set_queue(surface, globals.queue);
        // An empty input region: the webview under the subsurface keeps every pointer event.
        let region = wl_proxy_marshal_flags(
            globals.compositor,
            WL_COMPOSITOR_CREATE_REGION,
            &raw const wl_region_interface,
            wl_proxy_get_version(globals.compositor),
            0,
            std::ptr::null_mut::<c_void>(),
        );
        if !region.is_null() {
            wl_proxy_set_queue(region, globals.queue);
            wl_proxy_marshal_flags(
                surface,
                WL_SURFACE_SET_INPUT_REGION,
                std::ptr::null(),
                wl_proxy_get_version(surface),
                0,
                region,
            );
            wl_proxy_marshal_flags(
                region,
                WL_REGION_DESTROY,
                std::ptr::null(),
                wl_proxy_get_version(region),
                MARSHAL_FLAG_DESTROY,
            );
        }
        let subsurface = wl_proxy_marshal_flags(
            globals.subcompositor,
            WL_SUBCOMPOSITOR_GET_SUBSURFACE,
            &raw const wl_subsurface_interface,
            wl_proxy_get_version(globals.subcompositor),
            0,
            std::ptr::null_mut::<c_void>(),
            surface,
            parent,
        );
        if subsurface.is_null() {
            wl_proxy_marshal_flags(
                surface,
                WL_SURFACE_DESTROY,
                std::ptr::null(),
                wl_proxy_get_version(surface),
                MARSHAL_FLAG_DESTROY,
            );
            return None;
        }
        wl_proxy_set_queue(subsurface, globals.queue);
        // Desync: frames show when the engine paints them, not at GTK's next commit.
        wl_proxy_marshal_flags(
            subsurface,
            WL_SUBSURFACE_SET_DESYNC,
            std::ptr::null(),
            wl_proxy_get_version(subsurface),
            0,
        );
        let viewport = wl_proxy_marshal_flags(
            globals.viewporter,
            WP_VIEWPORTER_GET_VIEWPORT,
            &raw const WP_VIEWPORT.0,
            wl_proxy_get_version(globals.viewporter),
            0,
            std::ptr::null_mut::<c_void>(),
            surface,
        );
        if viewport.is_null() {
            wl_proxy_marshal_flags(
                subsurface,
                WL_SUBSURFACE_DESTROY,
                std::ptr::null(),
                wl_proxy_get_version(subsurface),
                MARSHAL_FLAG_DESTROY,
            );
            wl_proxy_marshal_flags(
                surface,
                WL_SURFACE_DESTROY,
                std::ptr::null(),
                wl_proxy_get_version(surface),
                MARSHAL_FLAG_DESTROY,
            );
            return None;
        }
        wl_proxy_set_queue(viewport, globals.queue);
        wl_display_flush(globals.display);
        Some(Presenter {
            parent,
            surface,
            subsurface,
            viewport,
            buffers: None,
            visible: false,
            attached: None,
            geometry: None,
            logical_bounds: None,
            client_area_origin: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
            commit_parent: None,
            disconnect_csd_hook: None,
            full_damage: true,
        })
    }
}

fn destroy_buffers(buffers: Buffers) {
    let mut tags = BUFFER_TAGS.lock();
    for tag in &buffers.tags {
        tags.remove(tag);
    }
    drop(tags);
    // SAFETY: the buffers and pool were created by `set_buffer` and are destroyed once here.
    unsafe {
        for buffer in buffers
            .buffers
            .into_iter()
            .filter(|buffer| !buffer.is_null())
        {
            wl_proxy_marshal_flags(
                buffer,
                WL_BUFFER_DESTROY,
                std::ptr::null(),
                wl_proxy_get_version(buffer),
                MARSHAL_FLAG_DESTROY,
            );
        }
        if !buffers.pool.is_null() {
            wl_proxy_marshal_flags(
                buffers.pool,
                WL_SHM_POOL_DESTROY,
                std::ptr::null(),
                wl_proxy_get_version(buffers.pool),
                MARSHAL_FLAG_DESTROY,
            );
        }
    }
}

fn destroy_presenter(display: *mut c_void, mut presenter: Presenter) {
    if let Some(disconnect) = presenter.disconnect_csd_hook.take() {
        disconnect();
    }
    if let Some(buffers) = presenter.buffers.take() {
        destroy_buffers(buffers);
    }
    // SAFETY: the presenter's own proxies, destroyed once, newest first.
    unsafe {
        wl_proxy_marshal_flags(
            presenter.viewport,
            WP_VIEWPORT_DESTROY,
            std::ptr::null(),
            wl_proxy_get_version(presenter.viewport),
            MARSHAL_FLAG_DESTROY,
        );
        wl_proxy_marshal_flags(
            presenter.subsurface,
            WL_SUBSURFACE_DESTROY,
            std::ptr::null(),
            wl_proxy_get_version(presenter.subsurface),
            MARSHAL_FLAG_DESTROY,
        );
        wl_proxy_marshal_flags(
            presenter.surface,
            WL_SURFACE_DESTROY,
            std::ptr::null(),
            wl_proxy_get_version(presenter.surface),
            MARSHAL_FLAG_DESTROY,
        );
        wl_display_flush(display);
    }
}

/// Makes sure tab `browser_id` has a subsurface on `window`. A tab that moved to another
/// window gets a new one there. Returns true when the subsurface is new: it shows nothing
/// until the engine paints the tab again.
pub fn attach<R: tauri::Runtime>(
    browser_id: &str,
    window: &tauri::Window<R>,
) -> Result<bool, OffscreenUnavailable> {
    super::ensure_wayland_osr_hooks();
    let (display, parent) =
        wayland_handles(window).ok_or(OffscreenUnavailable::NoWaylandSurface)?;
    let mut state = STATE.lock();
    let display = globals_for(&mut state, display)?.display;
    if state
        .presenters
        .get(browser_id)
        .is_some_and(|presenter| presenter.parent == parent)
    {
        return Ok(false);
    }
    let State {
        globals,
        presenters,
        announced,
    } = &mut *state;
    let Some(Ok(globals)) = globals.as_ref() else {
        return Err(OffscreenUnavailable::NoWaylandSurface);
    };
    let Some(mut presenter) = create_presenter(globals, parent) else {
        return Err(OffscreenUnavailable::NoSubcompositor);
    };
    attach_gtk_csd_hooks(browser_id, window, &mut presenter);
    // A buffer announced before this subsurface existed.
    if let Some(announced) = announced.get(browser_id) {
        make_buffers(globals, &mut presenter, browser_id, announced);
    }
    if let Some(old) = presenters.insert(browser_id.to_string(), presenter) {
        destroy_presenter(display, old);
    }
    Ok(true)
}

/// Removes the tab's subsurface (the tab closed or its engine ended).
pub fn forget(browser_id: &str) {
    let mut state = STATE.lock();
    state.announced.remove(browser_id);
    let Some(presenter) = state.presenters.remove(browser_id) else {
        return;
    };
    if let Some(Ok(globals)) = state.globals.as_ref() {
        destroy_presenter(globals.display, presenter);
    }
}

/// The engine announced a new shared buffer for the tab: opens the file, unlinks it, keeps it,
/// and makes its slots `wl_buffer`s of the tab's subsurface when it has one. Returns false
/// when the file or layout is not usable.
pub fn set_buffer(
    browser_id: &str,
    generation: u32,
    layout: ferryx_browser_engine_protocol::osr::BufferLayout,
    path: &str,
) -> bool {
    let file = match std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
    {
        Ok(file) => file,
        Err(error) => {
            tracing::warn!(%browser_id, %error, "could not open an off-screen tab's frame buffer");
            return false;
        }
    };
    // The file lives on as long as an open descriptor or mapping does; its name is not needed.
    let _ = std::fs::remove_file(path);
    let size = file.metadata().map(|meta| meta.len()).unwrap_or(0);
    if size < layout.total_len() as u64 || layout.total_len() > i32::MAX as usize {
        tracing::warn!(%browser_id, size, "an off-screen tab's frame buffer is smaller than its layout");
        return false;
    }
    let mut state = STATE.lock();
    let State {
        globals,
        presenters,
        announced,
    } = &mut *state;
    let announced = announced
        .entry(browser_id.to_string())
        .insert_entry(Announced {
            generation,
            layout,
            file,
        })
        .into_mut();
    let (Some(Ok(globals)), Some(presenter)) = (globals.as_ref(), presenters.get_mut(browser_id))
    else {
        // Shown once the tab has a subsurface (`attach`).
        return true;
    };
    make_buffers(globals, presenter, browser_id, announced)
}

/// Makes the slots of `announced` the `wl_buffer`s of `presenter`, replacing its old ones.
/// Returns false when the compositor refused one of them.
fn make_buffers(
    globals: &Globals,
    presenter: &mut Presenter,
    browser_id: &str,
    announced: &Announced,
) -> bool {
    use std::os::fd::AsRawFd;
    let Announced {
        generation,
        layout,
        file,
    } = announced;
    let (generation, layout) = (*generation, *layout);
    let (shm, queue, display) = (globals.shm, globals.queue, globals.display);
    // SAFETY: `shm` is bound on our queue; libwayland dups the descriptor, so the file can
    // close after this call. Each buffer lies inside the pool (`BufferLayout::checked`).
    unsafe {
        let pool = wl_proxy_marshal_flags(
            shm,
            WL_SHM_CREATE_POOL,
            &raw const wl_shm_pool_interface,
            wl_proxy_get_version(shm),
            0,
            std::ptr::null_mut::<c_void>(),
            file.as_raw_fd(),
            layout.total_len() as c_int,
        );
        if pool.is_null() {
            return false;
        }
        wl_proxy_set_queue(pool, queue);
        let mut buffers = Vec::with_capacity(layout.slots as usize);
        let mut tags = Vec::with_capacity(layout.slots as usize);
        for slot in 0..layout.slots {
            let offset = layout.slot_offset(slot).unwrap_or(0) as c_int;
            let buffer = wl_proxy_marshal_flags(
                pool,
                WL_SHM_POOL_CREATE_BUFFER,
                &raw const wl_buffer_interface,
                wl_proxy_get_version(pool),
                0,
                std::ptr::null_mut::<c_void>(),
                offset,
                layout.width as c_int,
                layout.height as c_int,
                layout.stride as c_int,
                WL_SHM_FORMAT_XRGB8888,
            );
            if buffer.is_null() {
                // Keeps the slot numbering; `present` refuses this slot.
                buffers.push(std::ptr::null_mut());
                continue;
            }
            wl_proxy_set_queue(buffer, queue);
            let tag = NEXT_TAG.fetch_add(1, Ordering::Relaxed);
            BUFFER_TAGS
                .lock()
                .insert(tag, (browser_id.to_string(), generation, slot));
            wl_proxy_add_listener(
                buffer,
                &BUFFER_LISTENER as *const WlBufferListener as *mut c_void,
                tag as *mut c_void,
            );
            buffers.push(buffer);
            tags.push(tag);
        }
        let complete = buffers.iter().all(|buffer| !buffer.is_null());
        let fresh = Buffers {
            generation,
            pool,
            buffers,
            tags,
            width: layout.width,
            height: layout.height,
        };
        if let Some(old) = presenter.buffers.replace(fresh) {
            destroy_buffers(old);
        }
        presenter.attached = None;
        presenter.full_damage = true;
        wl_display_flush(display);
        complete
    }
}

/// Shows slot `slot` of buffer `generation`, damaged in `damage` (buffer pixels; empty means
/// all). Returns false when the frame is not shown, so its slot goes straight back.
pub fn present(
    browser_id: &str,
    generation: u32,
    slot: u32,
    damage: &[ferryx_browser_engine_protocol::Rect],
) -> bool {
    let mut state = STATE.lock();
    let Some(Ok(globals)) = state.globals.as_ref() else {
        return false;
    };
    let display = globals.display;
    let Some(presenter) = state.presenters.get_mut(browser_id) else {
        return false;
    };
    let shown = presenter.visible
        && presenter.geometry.is_some()
        && presenter
            .buffers
            .as_ref()
            .is_some_and(|buffers| buffers.generation == generation);
    if !shown {
        presenter.full_damage = true;
        return false;
    }
    let Some(buffers) = presenter.buffers.as_ref() else {
        return false;
    };
    let Some(buffer) = buffers
        .buffers
        .get(slot as usize)
        .copied()
        .filter(|buffer| !buffer.is_null())
    else {
        return false;
    };
    let full = [ferryx_browser_engine_protocol::Rect {
        x: 0,
        y: 0,
        width: buffers.width as i32,
        height: buffers.height as i32,
    }];
    let damage = if std::mem::take(&mut presenter.full_damage) || damage.is_empty() {
        &full[..]
    } else {
        damage
    };
    // SAFETY: the surface and buffer are this presenter's live proxies.
    unsafe {
        let surface = presenter.surface;
        let version = wl_proxy_get_version(surface);
        wl_proxy_marshal_flags(
            surface,
            WL_SURFACE_ATTACH,
            std::ptr::null(),
            version,
            0,
            buffer,
            0 as c_int,
            0 as c_int,
        );
        for rect in damage {
            if version >= 4 {
                wl_proxy_marshal_flags(
                    surface,
                    WL_SURFACE_DAMAGE_BUFFER,
                    std::ptr::null(),
                    version,
                    0,
                    rect.x,
                    rect.y,
                    rect.width,
                    rect.height,
                );
            } else {
                wl_proxy_marshal_flags(
                    surface,
                    WL_SURFACE_DAMAGE,
                    std::ptr::null(),
                    version,
                    0,
                    0 as c_int,
                    0 as c_int,
                    i32::MAX,
                    i32::MAX,
                );
            }
        }
        wl_proxy_marshal_flags(surface, WL_SURFACE_COMMIT, std::ptr::null(), version, 0);
        wl_display_flush(display);
    }
    presenter.attached = Some((generation, slot));
    true
}

/// Places the tab's subsurface over the pane (`bounds` in logical pixels of the window).
pub fn place(browser_id: &str, bounds: &LogicalRect) {
    let mut state = STATE.lock();
    let Some(Ok(globals)) = state.globals.as_ref() else {
        return;
    };
    let display = globals.display;
    let Some(presenter) = state.presenters.get_mut(browser_id) else {
        return;
    };
    let raw_bounds = (
        bounds.x.round() as i32,
        bounds.y.round() as i32,
        (bounds.width.round() as i32).max(1),
        (bounds.height.round() as i32).max(1),
    );
    presenter.logical_bounds = Some(raw_bounds);
    let commit_parent = apply_presenter_geometry(display, presenter);
    drop(state);
    if let Some(commit_parent) = commit_parent {
        commit_parent();
    }
}

fn apply_presenter_geometry(
    display: *mut c_void,
    presenter: &mut Presenter,
) -> Option<std::sync::Arc<dyn Fn() + Send + Sync>> {
    let (bx, by, bw, bh) = presenter.logical_bounds?;
    let packed = presenter
        .client_area_origin
        .load(std::sync::atomic::Ordering::Relaxed);
    let origin_x = (packed >> 32) as u32 as i32;
    let origin_y = packed as u32 as i32;
    let geometry = (
        bx.saturating_add(origin_x),
        by.saturating_add(origin_y),
        bw,
        bh,
    );
    if presenter.geometry == Some(geometry) {
        return None;
    }
    presenter.geometry = Some(geometry);
    // SAFETY: this presenter's live proxies. The position applies at GTK's next commit of the
    // window; the destination with this surface's next commit.
    unsafe {
        wl_proxy_marshal_flags(
            presenter.subsurface,
            WL_SUBSURFACE_SET_POSITION,
            std::ptr::null(),
            wl_proxy_get_version(presenter.subsurface),
            0,
            geometry.0,
            geometry.1,
        );
        wl_proxy_marshal_flags(
            presenter.viewport,
            WP_VIEWPORT_SET_DESTINATION,
            std::ptr::null(),
            wl_proxy_get_version(presenter.viewport),
            0,
            geometry.2,
            geometry.3,
        );
        if presenter.attached.is_some() {
            wl_proxy_marshal_flags(
                presenter.surface,
                WL_SURFACE_COMMIT,
                std::ptr::null(),
                wl_proxy_get_version(presenter.surface),
                0,
            );
        }
        wl_display_flush(display);
    }
    presenter.commit_parent.clone()
}

fn reapply_origin_for_tab(browser_id: &str) -> bool {
    let mut state = STATE.lock();
    let Some(Ok(globals)) = state.globals.as_ref() else {
        return false;
    };
    let display = globals.display;
    let Some(presenter) = state.presenters.get_mut(browser_id) else {
        return false;
    };
    apply_presenter_geometry(display, presenter).is_some()
}

thread_local! {
    static CSD_ORIGIN_HANDLERS: std::cell::RefCell<
        HashMap<
            u64,
            (
                gtk::glib::WeakRef<gtk::ApplicationWindow>,
                gtk::glib::SignalHandlerId,
            ),
        >,
    > = std::cell::RefCell::new(HashMap::new());
}

static NEXT_CSD_HOOK_TOKEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

fn disconnect_csd_hook_token(token: u64) {
    use gtk::prelude::*;
    if !gtk::is_initialized_main_thread() {
        return;
    }
    let entry = CSD_ORIGIN_HANDLERS.with(|map| map.borrow_mut().remove(&token));
    if let Some((weak_win, handler_id)) = entry {
        if let Some(win) = weak_win.upgrade() {
            win.disconnect(handler_id);
        }
    }
}

fn attach_gtk_csd_hooks<R: tauri::Runtime>(
    browser_id: &str,
    window: &tauri::Window<R>,
    presenter: &mut Presenter,
) {
    use gtk::prelude::*;
    let origin_slot = std::sync::Arc::clone(&presenter.client_area_origin);
    let read_origin = |win: &gtk::ApplicationWindow| -> u64 {
        let (x, y) = win
            .child()
            .and_then(|child| child.translate_coordinates(win, 0, 0))
            .map(|(x, y)| (x.max(0), y.max(0)))
            .unwrap_or((0, 0));
        ((x as u32 as u64) << 32) | (y as u32 as u64)
    };
    let token = NEXT_CSD_HOOK_TOKEN.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let cancelled = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let cancelled_for_setup = std::sync::Arc::clone(&cancelled);
    let tab_id = browser_id.to_string();
    let hook_win = window.clone();
    let _ = window.run_on_main_thread(move || {
        if cancelled_for_setup.load(std::sync::atomic::Ordering::Acquire) {
            return;
        }
        if let Ok(gtk_win) = hook_win.gtk_window() {
            let initial = read_origin(&gtk_win);
            origin_slot.store(initial, std::sync::atomic::Ordering::Relaxed);
            if reapply_origin_for_tab(&tab_id) {
                gtk_win.queue_draw();
            }
            let slot = std::sync::Arc::clone(&origin_slot);
            let resize_tab_id = tab_id.clone();
            let handler_id = gtk_win.connect_size_allocate(move |win, _alloc| {
                let updated = read_origin(win);
                let prev = slot.swap(updated, std::sync::atomic::Ordering::Relaxed);
                if prev != updated && reapply_origin_for_tab(&resize_tab_id) {
                    win.queue_draw();
                }
            });
            CSD_ORIGIN_HANDLERS.with(|map| {
                map.borrow_mut()
                    .insert(token, (gtk_win.downgrade(), handler_id));
            });
        }
    });
    let drop_win = window.clone();
    presenter.disconnect_csd_hook = Some(Box::new(move || {
        cancelled.store(true, std::sync::atomic::Ordering::Release);
        if gtk::is_initialized_main_thread() {
            disconnect_csd_hook_token(token);
        } else {
            let _ = drop_win.run_on_main_thread(move || {
                disconnect_csd_hook_token(token);
            });
        }
    }));
    let commit_win = window.clone();
    presenter.commit_parent = Some(std::sync::Arc::new(move || {
        let target = commit_win.clone();
        let _ = commit_win.run_on_main_thread(move || {
            if let Ok(gtk_win) = target.gtk_window() {
                gtk_win.queue_draw();
            }
        });
    }));
}

/// Shows or hides the tab's subsurface. Hidden, it has no buffer, so the compositor draws
/// nothing over the pane (drags, menus over the pane, inactive tabs).
pub fn set_visible(browser_id: &str, visible: bool) {
    let mut state = STATE.lock();
    let Some(Ok(globals)) = state.globals.as_ref() else {
        return;
    };
    let display = globals.display;
    let Some(presenter) = state.presenters.get_mut(browser_id) else {
        return;
    };
    if presenter.visible == visible {
        return;
    }
    presenter.visible = visible;
    presenter.full_damage = true;
    if !visible && presenter.attached.take().is_some() {
        // SAFETY: this presenter's live surface; a null buffer unmaps the subsurface.
        unsafe {
            let version = wl_proxy_get_version(presenter.surface);
            wl_proxy_marshal_flags(
                presenter.surface,
                WL_SURFACE_ATTACH,
                std::ptr::null(),
                version,
                0,
                std::ptr::null_mut::<c_void>(),
                0 as c_int,
                0 as c_int,
            );
            wl_proxy_marshal_flags(
                presenter.surface,
                WL_SURFACE_COMMIT,
                std::ptr::null(),
                version,
                0,
            );
            wl_display_flush(display);
        }
    }
}
