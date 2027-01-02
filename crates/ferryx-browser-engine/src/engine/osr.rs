//! Windowless (off-screen) tabs: a native Wayland Ferryx window, or a headless engine.
//!
//! A Wayland window cannot hold another process's surface, and a headless engine (any OS) has
//! no Ferryx window at all, so the engine started with `--ferryx-osr` makes every tab a
//! windowless browser: CEF paints the page into memory (`OnPaint`, BGRA with dirty rectangles)
//! and this module copies the changed parts into a shared-memory buffer Ferryx reads (Wayland:
//! shown on a `wl_subsurface` over the pane; headless: copied out per frame). See the
//! protocol's `osr` module for the buffer and its slots. Only the damage of each frame is copied, and no
//! pixel crosses the pipe: a frame is one `osr-frame` line.
//!
//! A `<select>` list or other popup widget arrives as its own paint (`PET_POPUP`); it is
//! composited over the page here, so Ferryx shows one surface.
//!
//! Input comes from Ferryx (the pane's webview element sees pointer, wheel, keys and input
//! method events, since the subsurface takes no input) as `osr-*` commands, sent on to CEF's
//! `Send*Event` calls.
//!
//! All state lives on CEF's UI thread, where every callback and command here runs.

use super::{EngineClient, Key, Pane, Surface, TABS, browser_settings, emit, key_of, with_pane};
use cef::*;
use ferryx_browser_engine_protocol::osr::{self as wire, BufferLayout, SLOT_COUNT, SlotDamage};
use ferryx_browser_engine_protocol::{
    ClosedReason, Event, ImeAction, KeyAction, MouseAction, MouseButton, Rect as WireRect,
};
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};

/// The switch Ferryx starts the engine with in a native Wayland session, or headless.
pub const SWITCH: &str = "ferryx-osr";

static ENABLED: AtomicBool = AtomicBool::new(false);

/// Whether this engine paints its tabs off screen. Set once, before CEF starts.
pub fn enabled() -> bool {
    ENABLED.load(Ordering::Relaxed)
}

/// Reads the switch from the engine's command line; true when windowless tabs are on.
pub fn configure(cmd_line: &CommandLine) -> bool {
    let on = cmd_line.has_switch(Some(&CefString::from(SWITCH))) == 1;
    ENABLED.store(on, Ordering::Relaxed);
    on
}

/// Frames per second CEF paints a windowless browser at.
const FRAME_RATE: i32 = 60;

#[cfg(target_os = "linux")]
/// The Ozone platform of an off-screen engine: X11 when an X server (XWayland) is there, so
/// the clipboard and Chromium's own windows (DevTools) work, otherwise headless.
pub fn ozone_platform() -> &'static str {
    if std::env::var_os("DISPLAY").is_some_and(|display| !display.is_empty()) {
        "x11"
    } else {
        "headless"
    }
}

/// A shared buffer file mapped into this process.
struct SharedBuffer {
    layout: BufferLayout,
    generation: u32,
    slots: SlotDamage,
    map: mapping::Mapping,
    path: std::path::PathBuf,
}

impl SharedBuffer {
    /// Creates a buffer file of `layout` in a directory private to the user and maps it.
    /// Ferryx opens and unlinks it after the announcement.
    fn create(layout: BufferLayout, generation: u32) -> std::io::Result<Self> {
        let mut nonce = [0u8; 8];
        getrandom::fill(&mut nonce).map_err(|error| std::io::Error::other(error.to_string()))?;
        let name = format!(
            "ferryx-osr-{}-{generation}-{}",
            std::process::id(),
            nonce
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>()
        );
        let path = mapping::buffer_dir().join(name);
        let file = mapping::create_file(&path)?;
        let len = layout.total_len();
        let map = match file.set_len(len as u64) {
            Ok(()) => mapping::Mapping::new(file, len),
            Err(error) => Err(error),
        };
        match map {
            Ok(map) => Ok(Self {
                slots: SlotDamage::new(&layout),
                layout,
                generation,
                map,
                path,
            }),
            Err(error) => {
                let _ = std::fs::remove_file(&path);
                Err(error)
            }
        }
    }

    fn slot_mut(&mut self, slot: u32) -> Option<&mut [u8]> {
        let offset = self.layout.slot_offset(slot)?;
        // SAFETY: the slot lies inside the mapping (`slot_offset` checked the index) and only
        // this thread writes to it while Ferryx does not hold it.
        Some(unsafe {
            std::slice::from_raw_parts_mut(self.map.ptr().add(offset), self.layout.slot_len())
        })
    }
}

impl Drop for SharedBuffer {
    fn drop(&mut self) {
        // The mapping goes first (Windows cannot delete a file with a mapped view); Ferryx
        // normally unlinked it already.
        self.map.unmap();
        let _ = std::fs::remove_file(&self.path);
    }
}

/// The shared file and its mapping, per OS. Ferryx reads the same file (Linux: `wl_shm` of
/// its fd; elsewhere positioned reads, which see a shared mapping's writes on every OS).
#[cfg(unix)]
mod mapping {
    use std::os::fd::AsRawFd;

    /// Linux: the user's runtime dir (tmpfs, 0700), else `/dev/shm`. macOS: the per-user
    /// temporary directory (`$TMPDIR`, 0700).
    pub fn buffer_dir() -> std::path::PathBuf {
        #[cfg(target_os = "linux")]
        {
            std::env::var_os("XDG_RUNTIME_DIR")
                .map(std::path::PathBuf::from)
                .filter(|dir| dir.is_dir())
                .unwrap_or_else(|| std::path::PathBuf::from("/dev/shm"))
        }
        #[cfg(not(target_os = "linux"))]
        {
            std::env::temp_dir()
        }
    }

    pub fn create_file(path: &std::path::Path) -> std::io::Result<std::fs::File> {
        use std::os::unix::fs::OpenOptionsExt;
        std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_CLOEXEC)
            .open(path)
    }

    pub struct Mapping {
        ptr: *mut u8,
        len: usize,
    }

    impl Mapping {
        /// Maps `len` bytes of `file`, which is at least that long. The descriptor closes on
        /// return; the mapping keeps the file.
        pub fn new(file: std::fs::File, len: usize) -> std::io::Result<Self> {
            // SAFETY: maps `len` bytes of a file sized to `len`; the mapping is unmapped
            // exactly once (`unmap`) and outlives the file descriptor, which is fine.
            let map = unsafe {
                libc::mmap(
                    std::ptr::null_mut(),
                    len,
                    libc::PROT_READ | libc::PROT_WRITE,
                    libc::MAP_SHARED,
                    file.as_raw_fd(),
                    0,
                )
            };
            if map == libc::MAP_FAILED {
                return Err(std::io::Error::last_os_error());
            }
            Ok(Self {
                ptr: map.cast(),
                len,
            })
        }

        pub fn ptr(&self) -> *mut u8 {
            self.ptr
        }

        pub fn unmap(&mut self) {
            if !self.ptr.is_null() {
                // SAFETY: `ptr` is the mapping `new` made, of exactly this length.
                unsafe { libc::munmap(self.ptr.cast(), self.len) };
                self.ptr = std::ptr::null_mut();
            }
        }
    }
}

#[cfg(windows)]
mod mapping {
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::{CloseHandle, GENERIC_READ, GENERIC_WRITE, HANDLE};
    use windows_sys::Win32::Storage::FileSystem::{DELETE, FILE_FLAG_DELETE_ON_CLOSE};
    use windows_sys::Win32::System::Memory::{
        CreateFileMappingW, FILE_MAP_WRITE, MEMORY_MAPPED_VIEW_ADDRESS, MapViewOfFile,
        PAGE_READWRITE, UnmapViewOfFile,
    };

    /// The per-user temporary directory (`%TEMP%`, under the user's profile).
    pub fn buffer_dir() -> std::path::PathBuf {
        std::env::temp_dir()
    }

    /// Opened, like every std file, with read, write and delete sharing (Ferryx opens it while
    /// the engine holds it, and deletes it), and deleted on close: Windows removes the file once
    /// the last handle goes, so an engine that crashes leaves no `ferryx-osr-*` file behind.
    pub fn create_file(path: &std::path::Path) -> std::io::Result<std::fs::File> {
        std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .access_mode(GENERIC_READ | GENERIC_WRITE | DELETE)
            .custom_flags(FILE_FLAG_DELETE_ON_CLOSE)
            .open(path)
    }

    pub struct Mapping {
        section: HANDLE,
        view: *mut u8,
        /// Held while the buffer lives: closing the last handle of a delete-on-close file
        /// deletes it, and a mapping alone holds no handle, so Ferryx could not open it.
        _file: std::fs::File,
    }

    impl Mapping {
        /// Maps `len` bytes of `file`, which is at least that long, and keeps `file` open.
        pub fn new(file: std::fs::File, len: usize) -> std::io::Result<Self> {
            let size = len as u64;
            // SAFETY: `file` is a live, writable file handle; the section and view are released
            // exactly once in `unmap`.
            unsafe {
                let section = CreateFileMappingW(
                    file.as_raw_handle() as HANDLE,
                    std::ptr::null(),
                    PAGE_READWRITE,
                    (size >> 32) as u32,
                    size as u32,
                    std::ptr::null(),
                );
                if section.is_null() {
                    return Err(std::io::Error::last_os_error());
                }
                let view = MapViewOfFile(section, FILE_MAP_WRITE, 0, 0, len);
                if view.Value.is_null() {
                    let error = std::io::Error::last_os_error();
                    CloseHandle(section);
                    return Err(error);
                }
                Ok(Self {
                    section,
                    view: view.Value.cast(),
                    _file: file,
                })
            }
        }

        pub fn ptr(&self) -> *mut u8 {
            self.view
        }

        pub fn unmap(&mut self) {
            // SAFETY: the view and section are the ones `new` made, released once.
            unsafe {
                if !self.view.is_null() {
                    UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS {
                        Value: self.view.cast(),
                    });
                    self.view = std::ptr::null_mut();
                }
                if !self.section.is_null() {
                    CloseHandle(self.section);
                    self.section = std::ptr::null_mut();
                }
            }
        }
    }
}

/// A popup widget (`<select>` list, date picker) painted over the page.
struct Popup {
    /// Where it is, in page pixels (device pixels from the view's top left).
    rect: WireRect,
    pixels: Vec<u8>,
    width: u32,
    height: u32,
}

/// One windowless browser's painting state.
struct Offscreen {
    /// The Ferryx tab it paints for; `None` for a popup window Ferryx has not adopted yet.
    tab: Option<String>,
    /// The pane in device pixels.
    width: u32,
    height: u32,
    scale: f32,
    visible: bool,
    /// The page's last full frame (BGRA), `view_width` x `view_height`.
    view: Vec<u8>,
    view_width: u32,
    view_height: u32,
    popup_shown: bool,
    popup: Option<Popup>,
    buffer: Option<SharedBuffer>,
    generation: u32,
    /// Damage of frames not shown yet (no free slot, hidden, not adopted).
    pending: Vec<WireRect>,
}

impl Offscreen {
    fn new(tab: Option<String>, rect: WireRect, visible: bool, scale: f32) -> Self {
        Self {
            tab,
            width: rect.width.max(1) as u32,
            height: rect.height.max(1) as u32,
            scale,
            visible,
            view: Vec::new(),
            view_width: 0,
            view_height: 0,
            popup_shown: false,
            popup: None,
            buffer: None,
            generation: 0,
            pending: Vec::new(),
        }
    }

    /// The view in DIP (what CEF lays the page out in).
    fn view_rect(&self) -> Rect {
        let scale = self.scale.max(0.1);
        Rect {
            x: 0,
            y: 0,
            width: ((self.width as f32 / scale).round() as i32).max(1),
            height: ((self.height as f32 / scale).round() as i32).max(1),
        }
    }

    /// Takes a `PET_VIEW` paint: copies its dirty rows into the page copy.
    fn paint_view(
        &mut self,
        dirty: &[Rect],
        buffer: *const u8,
        width: u32,
        height: u32,
    ) -> Vec<WireRect> {
        let len = width as usize * height as usize * 4;
        // SAFETY: CEF hands a `width` x `height` BGRA buffer valid for this callback.
        let source = unsafe { std::slice::from_raw_parts(buffer, len) };
        if self.view_width != width || self.view_height != height || self.view.len() != len {
            self.view = source.to_vec();
            self.view_width = width;
            self.view_height = height;
            return vec![WireRect {
                x: 0,
                y: 0,
                width: width as i32,
                height: height as i32,
            }];
        }
        let rects: Vec<WireRect> = dirty.iter().map(wire_rect).collect();
        let rects = wire::normalize(&rects, width, height);
        copy_rects(
            &mut self.view,
            source,
            width as usize * 4,
            width as usize * 4,
            &rects,
        );
        rects
    }

    /// Takes a `PET_POPUP` paint: the popup's own pixels.
    fn paint_popup(&mut self, buffer: *const u8, width: u32, height: u32) -> Vec<WireRect> {
        let Some(popup) = self.popup.as_mut() else {
            return Vec::new();
        };
        let len = width as usize * height as usize * 4;
        // SAFETY: as in `paint_view`.
        let source = unsafe { std::slice::from_raw_parts(buffer, len) };
        popup.pixels.clear();
        popup.pixels.extend_from_slice(source);
        popup.width = width;
        popup.height = height;
        popup.rect.width = width as i32;
        popup.rect.height = height as i32;
        vec![popup.rect]
    }

    /// Shows the page copy (with the popup over it) through a free slot, or keeps the damage
    /// for later when none is free or nothing shows the tab.
    fn present(&mut self, damage: Vec<WireRect>) {
        self.pending.extend(damage);
        let Some(tab) = self
            .tab
            .clone()
            .filter(|_| self.visible && !self.view.is_empty())
        else {
            // Nothing shows it now; what changed is kept (bounded) for when something does.
            self.pending = wire::normalize(
                &self.pending,
                self.view_width.max(1),
                self.view_height.max(1),
            );
            return;
        };
        let (width, height) = (self.view_width, self.view_height);
        let replace = self
            .buffer
            .as_ref()
            .is_none_or(|buffer| buffer.layout.width != width || buffer.layout.height != height);
        if replace {
            let Some(layout) = BufferLayout::new(width, height, SLOT_COUNT) else {
                return;
            };
            self.generation = self.generation.wrapping_add(1);
            match SharedBuffer::create(layout, self.generation) {
                Ok(buffer) => {
                    emit(Event::OsrBuffer {
                        tab: tab.clone(),
                        generation: buffer.generation,
                        width,
                        height,
                        stride: layout.stride,
                        slots: layout.slots,
                        path: buffer.path.display().to_string(),
                    });
                    self.buffer = Some(buffer);
                    self.pending = vec![layout.full_rect()];
                }
                Err(error) => {
                    eprintln!(
                        "ferryx-engine: osr {tab}: no shared buffer for {width}x{height}: {error}"
                    );
                    self.buffer = None;
                    return;
                }
            }
        }
        let Some(buffer) = self.buffer.as_mut() else {
            return;
        };
        let Some(slot) = buffer.slots.acquire() else {
            buffer.slots.drop_frame(&self.pending);
            return;
        };
        let damage = wire::normalize(&std::mem::take(&mut self.pending), width, height);
        let copy = buffer.slots.write(slot, &damage);
        let stride = buffer.layout.stride as usize;
        let popup = self.popup.as_ref().filter(|_| self.popup_shown);
        let Some(target) = buffer.slot_mut(slot) else {
            return;
        };
        copy_rects(target, &self.view, stride, width as usize * 4, &copy);
        if let Some(popup) = popup {
            composite_popup(target, stride, width, height, popup, &copy);
        }
        let generation = buffer.generation;
        emit(Event::OsrFrame {
            tab,
            generation,
            slot,
            damage,
        });
    }

    fn release(&mut self, generation: u32, slot: u32) {
        let Some(buffer) = self
            .buffer
            .as_mut()
            .filter(|buffer| buffer.generation == generation)
        else {
            return;
        };
        let was_starved = buffer.slots.acquire().is_none();
        buffer.slots.release(slot);
        // A frame was dropped for want of a slot: show what it changed now.
        if was_starved && !self.pending.is_empty() {
            self.present(Vec::new());
        }
    }

    fn popup_rect_damage(&self) -> Vec<WireRect> {
        self.popup
            .as_ref()
            .map(|popup| vec![popup.rect])
            .unwrap_or_default()
    }
}

fn wire_rect(rect: &Rect) -> WireRect {
    WireRect {
        x: rect.x,
        y: rect.y,
        width: rect.width,
        height: rect.height,
    }
}

/// Copies `rects` (pixels, already clipped to both images) from `source` to `target`.
fn copy_rects(
    target: &mut [u8],
    source: &[u8],
    target_stride: usize,
    source_stride: usize,
    rects: &[WireRect],
) {
    for rect in rects {
        let (x, width) = (rect.x as usize * 4, rect.width as usize * 4);
        for row in rect.y as usize..(rect.y + rect.height) as usize {
            let from = row * source_stride + x;
            let to = row * target_stride + x;
            if let (Some(source), Some(target)) = (
                source.get(from..from + width),
                target.get_mut(to..to + width),
            ) {
                target.copy_from_slice(source);
            }
        }
    }
}

/// Draws `popup` over the parts of `rects` it covers.
fn composite_popup(
    target: &mut [u8],
    stride: usize,
    width: u32,
    height: u32,
    popup: &Popup,
    rects: &[WireRect],
) {
    let Some(area) = wire::clip(popup.rect, width, height) else {
        return;
    };
    for rect in rects {
        let x0 = rect.x.max(area.x);
        let y0 = rect.y.max(area.y);
        let x1 = (rect.x + rect.width).min(area.x + area.width);
        let y1 = (rect.y + rect.height).min(area.y + area.height);
        if x1 <= x0 || y1 <= y0 {
            continue;
        }
        let bytes = (x1 - x0) as usize * 4;
        for row in y0..y1 {
            let from = (row - popup.rect.y) as usize * popup.width as usize * 4
                + (x0 - popup.rect.x) as usize * 4;
            let to = row as usize * stride + x0 as usize * 4;
            if let (Some(source), Some(target)) = (
                popup.pixels.get(from..from + bytes),
                target.get_mut(to..to + bytes),
            ) {
                target.copy_from_slice(source);
            }
        }
    }
}

thread_local! {
    /// Painting state per windowless browser, by CEF browser id.
    static VIEWS: RefCell<HashMap<i32, Offscreen>> = RefCell::new(HashMap::new());
    /// The state of a browser being created: CEF can ask for its view size before
    /// `browser_host_create_browser_sync` returns its id.
    static CREATING: RefCell<Option<Offscreen>> = const { RefCell::new(None) };
    /// The device scale of the session, from the last `osr-scale` of any tab: what a popup
    /// window starts with.
    static SESSION_SCALE: Cell<f32> = const { Cell::new(1.0) };
}

fn with_state<T>(browser: &Browser, f: impl FnOnce(&mut Offscreen) -> T) -> Option<T> {
    let id = browser.identifier();
    VIEWS.with_borrow_mut(|views| views.get_mut(&id).map(f))
}

/// Whether a windowless browser is being created right now (`open`): its `on_after_created`
/// is not a popup's.
pub fn is_creating() -> bool {
    CREATING.with_borrow(Option::is_some)
}

fn with_state_or_creating<T>(
    browser: Option<&mut Browser>,
    f: impl FnOnce(&mut Offscreen) -> T,
) -> Option<T> {
    let mut f = Some(f);
    if let Some(browser) = browser.as_deref() {
        let id = browser.identifier();
        let found = VIEWS
            .with_borrow_mut(|views| views.get_mut(&id).map(|state| (f.take().unwrap())(state)));
        if found.is_some() {
            return found;
        }
    }
    CREATING.with_borrow_mut(|creating| creating.as_mut().map(|state| (f.take().unwrap())(state)))
}

fn with_tab<T>(tab: &str, f: impl FnOnce(&Browser, &mut Offscreen) -> T) -> Option<T> {
    let browser = TABS.with_borrow(|tabs| match tabs.get(tab).map(|pane| &pane.surface) {
        Some(Surface::Offscreen(browser)) => Some(browser.clone()),
        _ => None,
    })?;
    with_state(&browser, |state| f(&browser, state))
}

/// Windowless settings for a new browser: the page background must be opaque, or CEF paints
/// a transparent page.
fn settings() -> BrowserSettings {
    let mut settings = browser_settings();
    if settings.background_color >> 24 != 0xFF {
        settings.background_color = 0xFFFF_FFFF;
    }
    settings.windowless_frame_rate = FRAME_RATE;
    settings
}

fn window_info() -> WindowInfo {
    WindowInfo::default().set_as_windowless(no_parent())
}

/// A windowless browser's parent window: none (an X window id on Linux, an `HWND` wrapper on
/// Windows, an `NSView` pointer on macOS).
fn no_parent() -> sys::cef_window_handle_t {
    #[cfg(target_os = "linux")]
    {
        0
    }
    #[cfg(target_os = "windows")]
    {
        Default::default()
    }
    #[cfg(target_os = "macos")]
    {
        std::ptr::null_mut()
    }
}

/// Makes `window_info` and `settings` of a popup the page opens windowless too.
pub fn prepare_popup(window_info: Option<&mut WindowInfo>, settings: Option<&mut BrowserSettings>) {
    if let Some(window_info) = window_info {
        *window_info = window_info.clone().set_as_windowless(no_parent());
    }
    if let Some(settings) = settings {
        if settings.background_color >> 24 != 0xFF {
            settings.background_color = 0xFFFF_FFFF;
        }
        settings.windowless_frame_rate = FRAME_RATE;
    }
}

/// Opens tab `tab` as a windowless browser, optionally isolated in an ephemeral `sub_profile`
/// in-memory `RequestContext`.
pub fn open(
    tab: String,
    rect: WireRect,
    visible: bool,
    url: &str,
    sub_profile: Option<String>,
) {
    let mut request_context = sub_profile
        .as_deref()
        .and_then(super::sub_profile_request_context);
    let mut client = EngineClient::new();
    CREATING.with_borrow_mut(|creating| {
        *creating = Some(Offscreen::new(
            Some(tab.clone()),
            rect,
            visible,
            SESSION_SCALE.get(),
        ));
    });
    let browser = browser_host_create_browser_sync(
        Some(&window_info()),
        Some(&mut client),
        Some(&CefString::from(url)),
        Some(&settings()),
        None,
        request_context.as_mut(),
    );
    let state = CREATING.with_borrow_mut(Option::take);
    let (Some(browser), Some(state)) = (browser, state) else {
        if let Some(sp) = sub_profile.as_deref() {
            super::release_unused_sub_profile(sp);
        }
        emit(Event::Closed {
            tab,
            reason: ClosedReason::CreateFailed,
        });
        return;
    };
    VIEWS.with_borrow_mut(|views| views.insert(browser.identifier(), state));
    let mut pane = Pane::with_surface(Surface::Offscreen(browser.clone()), rect, visible);
    pane.sub_profile = sub_profile;
    TABS.with_borrow_mut(|tabs| tabs.insert(tab.clone(), pane));
    super::register_browser_key(browser.identifier(), Key::Tab(tab.clone()));
    if let Some(host) = browser.host() {
        host.was_hidden((!visible) as _);
    }
    emit(Event::Created { tab, handle: 0 });
}

/// A windowless popup the page opened (`on_after_created`): held until Ferryx adopts it.
pub fn hold_popup(
    browser: &Browser,
    disposition: Option<&str>,
    opener: Option<String>,
    sub_profile: Option<String>,
) {
    let id = super::NEXT_POPUP.get();
    super::NEXT_POPUP.set(id + 1);
    VIEWS.with_borrow_mut(|views| {
        views.insert(
            browser.identifier(),
            Offscreen::new(
                None,
                WireRect {
                    x: 0,
                    y: 0,
                    width: 800,
                    height: 600,
                },
                false,
                SESSION_SCALE.get(),
            ),
        )
    });
    let url = browser
        .main_frame()
        .map(|frame| CefString::from(&frame.url()).to_string())
        .unwrap_or_default();
    let mut pane = Pane::with_surface(
        Surface::Offscreen(browser.clone()),
        WireRect::default(),
        false,
    );
    pane.url = url.clone();
    pane.disposition = disposition.map(str::to_string);
    pane.opener = opener.clone();
    pane.sub_profile = sub_profile;
    super::POPUPS.with_borrow_mut(|popups| popups.insert(id, pane));
    super::register_browser_key(browser.identifier(), Key::Popup(id));
    emit(Event::Popup {
        popup: id,
        handle: 0,
        url,
        disposition: disposition.map(str::to_string),
        opener,
    });
}

/// The popup became Ferryx tab `tab` (`adopt`): its frames go to that tab from now on.
pub fn adopted(tab: &str) {
    with_tab(tab, |browser, state| {
        state.tab = Some(tab.to_string());
        if let Some(host) = browser.host() {
            host.invalidate(PaintElementType::VIEW);
        }
    });
}

/// The browser closed: its buffer and any pending context menus go.
pub fn forget(browser: &Browser) {
    let tab = VIEWS.with_borrow_mut(|views| {
        views
            .remove(&browser.identifier())
            .and_then(|state| state.tab)
    });
    if let Some(tab) = tab {
        cancel_pending_context_menus(&tab, false);
    }
}

pub fn set_bounds(tab: &str, rect: WireRect) {
    with_tab(tab, |browser, state| {
        state.width = rect.width.max(1) as u32;
        state.height = rect.height.max(1) as u32;
        if let Some(host) = browser.host() {
            host.was_resized();
        }
    });
}

pub fn set_visible(tab: &str, visible: bool) {
    with_tab(tab, |browser, state| {
        state.visible = visible;
        if let Some(host) = browser.host() {
            host.was_hidden((!visible) as _);
            if visible {
                host.invalidate(PaintElementType::VIEW);
            }
        }
    });
}

pub fn set_scale(tab: &str, scale_permille: u32) {
    let scale = scale_permille as f32 / 1000.0;
    SESSION_SCALE.set(scale);
    with_tab(tab, |browser, state| {
        if (state.scale - scale).abs() < f32::EPSILON {
            return;
        }
        state.scale = scale;
        if let Some(host) = browser.host() {
            host.notify_screen_info_changed();
            host.was_resized();
        }
    });
}

pub fn release(tab: &str, generation: u32, slot: u32) {
    with_tab(tab, |_, state| state.release(generation, slot));
}

fn host_of(tab: &str) -> Option<BrowserHost> {
    with_tab(tab, |browser, _| browser.host()).flatten()
}

pub fn mouse(
    tab: &str,
    action: MouseAction,
    x: i32,
    y: i32,
    button: MouseButton,
    clicks: u32,
    modifiers: u32,
) {
    let Some(host) = host_of(tab) else { return };
    let event = MouseEvent { x, y, modifiers };
    match action {
        MouseAction::Move => host.send_mouse_move_event(Some(&event), 0),
        MouseAction::Leave => host.send_mouse_move_event(Some(&event), 1),
        MouseAction::Down | MouseAction::Up => {
            let button = match button {
                MouseButton::Left | MouseButton::None => MouseButtonType::LEFT,
                MouseButton::Middle => MouseButtonType::MIDDLE,
                MouseButton::Right => MouseButtonType::RIGHT,
            };
            host.send_mouse_click_event(
                Some(&event),
                button,
                (action == MouseAction::Up) as _,
                clicks.clamp(1, 3) as _,
            );
        }
    }
}

pub fn wheel(tab: &str, x: i32, y: i32, delta_x: i32, delta_y: i32, modifiers: u32) {
    if let Some(host) = host_of(tab) {
        host.send_mouse_wheel_event(Some(&MouseEvent { x, y, modifiers }), delta_x, delta_y);
    }
}

pub fn key(
    tab: &str,
    action: KeyAction,
    key_code: i32,
    native_code: i32,
    character: u32,
    modifiers: u32,
) {
    let Some(host) = host_of(tab) else { return };
    let type_ = match action {
        KeyAction::Down => KeyEventType::RAWKEYDOWN,
        KeyAction::Up => KeyEventType::KEYUP,
        KeyAction::Char => KeyEventType::CHAR,
    };
    let event = KeyEvent {
        size: std::mem::size_of::<sys::cef_key_event_t>(),
        type_,
        modifiers,
        windows_key_code: key_code,
        native_key_code: native_code,
        is_system_key: 0,
        character: character as _,
        unmodified_character: character as _,
        focus_on_editable_field: 0,
    };
    host.send_key_event(Some(&event));
}

pub fn ime(tab: &str, action: ImeAction) {
    let Some(host) = host_of(tab) else { return };
    // No replacement: the composition replaces itself.
    let none = Range {
        from: u32::MAX,
        to: u32::MAX,
    };
    match action {
        ImeAction::Set { text, start, end } => {
            let length = text.encode_utf16().count() as u32;
            let underline = CompositionUnderline {
                size: std::mem::size_of::<sys::cef_composition_underline_t>(),
                range: Range {
                    from: 0,
                    to: length,
                },
                color: 0xFF00_0000,
                background_color: 0,
                thick: 0,
                style: CompositionUnderlineStyle::SOLID,
            };
            host.ime_set_composition(
                Some(&CefString::from(text.as_str())),
                Some(&[underline]),
                Some(&none),
                Some(&Range {
                    from: start.min(length),
                    to: end.min(length),
                }),
            );
        }
        ImeAction::Commit { text } => {
            host.ime_commit_text(Some(&CefString::from(text.as_str())), Some(&none), 0)
        }
        ImeAction::Finish => host.ime_finish_composing_text(0),
        ImeAction::Cancel => host.ime_cancel_composition(),
    }
}

pub fn focus(tab: &str, focused: bool) {
    if let Some(host) = host_of(tab) {
        host.set_focus(focused as _);
    }
}

/// The CSS cursor keyword for a CEF cursor type.
pub fn cursor_name(cursor: CursorType) -> &'static str {
    match cursor {
        CursorType::CROSS => "crosshair",
        CursorType::HAND => "pointer",
        CursorType::IBEAM => "text",
        CursorType::WAIT => "wait",
        CursorType::HELP => "help",
        CursorType::EASTRESIZE => "e-resize",
        CursorType::NORTHRESIZE => "n-resize",
        CursorType::NORTHEASTRESIZE => "ne-resize",
        CursorType::NORTHWESTRESIZE => "nw-resize",
        CursorType::SOUTHRESIZE => "s-resize",
        CursorType::SOUTHEASTRESIZE => "se-resize",
        CursorType::SOUTHWESTRESIZE => "sw-resize",
        CursorType::WESTRESIZE => "w-resize",
        CursorType::NORTHSOUTHRESIZE => "ns-resize",
        CursorType::EASTWESTRESIZE => "ew-resize",
        CursorType::NORTHEASTSOUTHWESTRESIZE => "nesw-resize",
        CursorType::NORTHWESTSOUTHEASTRESIZE => "nwse-resize",
        CursorType::COLUMNRESIZE => "col-resize",
        CursorType::ROWRESIZE => "row-resize",
        CursorType::MIDDLEPANNING | CursorType::MOVE => "move",
        CursorType::VERTICALTEXT => "vertical-text",
        CursorType::CELL => "cell",
        CursorType::CONTEXTMENU => "context-menu",
        CursorType::ALIAS => "alias",
        CursorType::PROGRESS => "progress",
        CursorType::NODROP | CursorType::NOTALLOWED | CursorType::DND_NONE => "not-allowed",
        CursorType::COPY | CursorType::DND_COPY => "copy",
        CursorType::NONE => "none",
        CursorType::ZOOMIN => "zoom-in",
        CursorType::ZOOMOUT => "zoom-out",
        CursorType::GRAB => "grab",
        CursorType::GRABBING => "grabbing",
        _ => "default",
    }
}

/// The page's cursor changed (`DisplayHandler::on_cursor_change`). True when the browser is
/// windowless, so CEF leaves the (nonexistent) window's cursor alone.
pub fn cursor_changed(browser: &mut Browser, cursor: CursorType) -> bool {
    if !enabled() {
        return false;
    }
    if let Some(Key::Tab(tab)) = key_of(browser) {
        emit(Event::OsrCursor {
            tab,
            cursor: cursor_name(cursor).to_string(),
        });
    }
    true
}

wrap_render_handler! {
    pub struct OsrRenderHandler;

    impl RenderHandler {
        fn view_rect(&self, browser: Option<&mut Browser>, rect: Option<&mut Rect>) {
            let view = with_state_or_creating(browser, |state| state.view_rect())
                .unwrap_or(Rect { x: 0, y: 0, width: 800, height: 600 });
            if let Some(rect) = rect {
                *rect = view;
            }
        }

        fn screen_point(
            &self,
            _browser: Option<&mut Browser>,
            view_x: ::std::os::raw::c_int,
            view_y: ::std::os::raw::c_int,
            screen_x: Option<&mut ::std::os::raw::c_int>,
            screen_y: Option<&mut ::std::os::raw::c_int>,
        ) -> ::std::os::raw::c_int {
            // No window position (Wayland, headless): the view's own coordinates are the best answer.
            if let (Some(screen_x), Some(screen_y)) = (screen_x, screen_y) {
                *screen_x = view_x;
                *screen_y = view_y;
                return 1;
            }
            0
        }

        fn screen_info(&self, browser: Option<&mut Browser>, screen_info: Option<&mut ScreenInfo>) -> ::std::os::raw::c_int {
            let Some(screen_info) = screen_info else { return 0 };
            let Some((scale, rect)) = with_state_or_creating(browser, |state| (state.scale, state.view_rect())) else {
                return 0;
            };
            screen_info.device_scale_factor = scale;
            screen_info.depth = 24;
            screen_info.depth_per_component = 8;
            screen_info.rect = rect.clone();
            screen_info.available_rect = rect;
            1
        }

        fn on_popup_show(&self, browser: Option<&mut Browser>, show: ::std::os::raw::c_int) {
            let Some(browser) = browser else { return };
            with_state(browser, |state| {
                let damage = state.popup_rect_damage();
                state.popup_shown = show != 0;
                if show == 0 {
                    state.popup = None;
                }
                state.present(damage);
            });
        }

        fn on_popup_size(&self, browser: Option<&mut Browser>, rect: Option<&Rect>) {
            let (Some(browser), Some(rect)) = (browser, rect) else { return };
            with_state(browser, |state| {
                // The popup's rectangle comes in DIP; its paint in pixels.
                let scale = state.scale;
                let placed = WireRect {
                    x: (rect.x as f32 * scale).round() as i32,
                    y: (rect.y as f32 * scale).round() as i32,
                    width: (rect.width as f32 * scale).round() as i32,
                    height: (rect.height as f32 * scale).round() as i32,
                };
                let mut damage = state.popup_rect_damage();
                damage.push(placed);
                match state.popup.as_mut() {
                    Some(popup) => popup.rect = placed,
                    None => state.popup = Some(Popup { rect: placed, pixels: Vec::new(), width: 0, height: 0 }),
                }
                state.present(damage);
            });
        }

        fn on_paint(
            &self,
            browser: Option<&mut Browser>,
            type_: PaintElementType,
            dirty_rects: Option<&[Rect]>,
            buffer: *const u8,
            width: ::std::os::raw::c_int,
            height: ::std::os::raw::c_int,
        ) {
            let Some(browser) = browser else { return };
            if buffer.is_null() || width <= 0 || height <= 0 {
                return;
            }
            let (width, height) = (width as u32, height as u32);
            with_state(browser, |state| {
                let damage = if type_ == PaintElementType::POPUP {
                    state.paint_popup(buffer, width, height)
                } else {
                    state.paint_view(dirty_rects.unwrap_or_default(), buffer, width, height)
                };
                state.present(damage);
            });
        }

        fn on_ime_composition_range_changed(
            &self,
            browser: Option<&mut Browser>,
            _selected_range: Option<&Range>,
            character_bounds: Option<&[Rect]>,
        ) {
            let (Some(browser), Some(bounds)) = (browser, character_bounds) else { return };
            let Some(last) = bounds.last() else { return };
            if let Some(Key::Tab(tab)) = key_of(browser) {
                emit(Event::OsrCaret { tab, rect: wire_rect(last) });
            }
        }
    }
}

thread_local! {
    static NEXT_CONTEXT_MENU_ID: Cell<u64> = const { Cell::new(1) };
    static PENDING_CONTEXT_MENUS: RefCell<
        HashMap<u64, (String, RunContextMenuCallback, std::collections::HashSet<i32>)>,
    > = RefCell::new(HashMap::new());
    /// Count of superseded menus per tab whose async `on_context_menu_dismissed` from CEF
    /// has not yet arrived, so cancelling menu #1 for menu #2 never evicts menu #2.
    static SUPERSEDED_DISMISSALS: RefCell<HashMap<String, usize>> = RefCell::new(HashMap::new());
}

/// Strips Chromium mnemonic ampersands (`&Copy` -> `Copy`) while preserving escaped `&&` -> `&`.
fn strip_mnemonic_ampersands(label: &str) -> String {
    let mut out = String::with_capacity(label.len());
    let mut chars = label.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '&' {
            if chars.peek() == Some(&'&') {
                chars.next();
                out.push('&');
            }
            continue;
        }
        out.push(ch);
    }
    out
}

const MAX_CONTEXT_MENU_ITEMS: usize = 256;
const MAX_CONTEXT_MENU_LABEL_CHARS: usize = 512;

fn truncate_label(label: &str) -> String {
    if label.chars().count() <= MAX_CONTEXT_MENU_LABEL_CHARS {
        return label.to_string();
    }
    label.chars().take(MAX_CONTEXT_MENU_LABEL_CHARS).collect()
}

fn serialize_menu_model(
    model: &MenuModel,
    depth: usize,
    total_items: &mut usize,
    allowed_command_ids: &mut std::collections::HashSet<i32>,
) -> Vec<serde_json::Value> {
    let count = model.count();
    let mut out = Vec::with_capacity(count.min(MAX_CONTEXT_MENU_ITEMS));
    for idx in 0..count {
        if *total_items >= MAX_CONTEXT_MENU_ITEMS || out.len() >= MAX_CONTEXT_MENU_ITEMS {
            break;
        }
        if model.is_visible_at(idx) == 0 {
            continue;
        }
        let kind = model.type_at(idx);
        if kind == MenuItemType::SEPARATOR {
            *total_items += 1;
            out.push(serde_json::json!({ "kind": "separator" }));
            continue;
        }
        let raw_label = CefString::from(&model.label_at(idx)).to_string();
        let label = truncate_label(&strip_mnemonic_ampersands(&raw_label));
        if kind == MenuItemType::SUBMENU {
            if depth >= 1 || model.is_enabled_at(idx) == 0 {
                continue;
            }
            if let Some(sub) = model.sub_menu_at(idx) {
                let mut sub_allowed = std::collections::HashSet::new();
                let children = serialize_menu_model(&sub, depth + 1, total_items, &mut sub_allowed);
                if has_clickable_item(&children) {
                    allowed_command_ids.extend(sub_allowed);
                    out.push(serde_json::json!({
                        "kind": "submenu",
                        "label": label,
                        "items": children,
                    }));
                }
            }
            continue;
        }
        if kind == MenuItemType::COMMAND
            || kind == MenuItemType::CHECK
            || kind == MenuItemType::RADIO
        {
            *total_items += 1;
            let command_id = model.command_id_at(idx);
            let enabled = model.is_enabled_at(idx) != 0;
            if enabled {
                allowed_command_ids.insert(command_id);
            }
            let mut item = serde_json::json!({
                "kind": "item",
                "id": command_id.to_string(),
                "label": label,
                "enabled": enabled,
            });
            if kind == MenuItemType::CHECK || kind == MenuItemType::RADIO {
                item["checked"] = serde_json::Value::Bool(model.is_checked_at(idx) != 0);
            }
            out.push(item);
        }
    }
    out
}

fn has_clickable_item(entries: &[serde_json::Value]) -> bool {
    entries
        .iter()
        .any(|entry| match entry.get("kind").and_then(|v| v.as_str()) {
            Some("item") => true,
            Some("submenu") => entry
                .get("items")
                .and_then(|v| v.as_array())
                .is_some_and(|children| has_clickable_item(children)),
            _ => false,
        })
}

fn cancel_pending_context_menus(tab: &str, expect_superseding_dismissal: bool) {
    let cancelled = PENDING_CONTEXT_MENUS.with_borrow_mut(|pending| {
        let stale: Vec<u64> = pending
            .iter()
            .filter(|(_, (owner, _, _))| owner == tab)
            .map(|(id, _)| *id)
            .collect();
        let mut out = Vec::with_capacity(stale.len());
        for id in stale {
            if let Some((_, cb, _)) = pending.remove(&id) {
                out.push(cb);
            }
        }
        out
    });
    if expect_superseding_dismissal && !cancelled.is_empty() {
        SUPERSEDED_DISMISSALS.with_borrow_mut(|map| {
            *map.entry(tab.to_string()).or_insert(0) += cancelled.len();
        });
    }
    for cb in cancelled {
        cb.cancel();
    }
}

/// Drops pending callbacks for a tab without calling `cancel()` (used when CEF already dismissed).
fn drop_pending_context_menus(tab: &str) {
    let ignored = SUPERSEDED_DISMISSALS.with_borrow_mut(|map| {
        if let Some(count) = map.get_mut(tab)
            && *count > 0
        {
            *count -= 1;
            if *count == 0 {
                map.remove(tab);
            }
            true
        } else {
            false
        }
    });
    if ignored {
        return;
    }
    PENDING_CONTEXT_MENUS.with_borrow_mut(|pending| {
        pending.retain(|_, (owner, _, _)| owner != tab);
    });
}

/// Cancels any pending OSR context menu held for `tab` when Ferryx closes the tab.
pub fn forget_tab(tab: &str) {
    SUPERSEDED_DISMISSALS.with_borrow_mut(|map| {
        map.remove(tab);
    });
    cancel_pending_context_menus(tab, false);
}

/// Cancels every pending OSR context menu before engine shutdown so no CEF callbacks leak.
pub fn cancel_all_context_menus() {
    SUPERSEDED_DISMISSALS.with_borrow_mut(|map| map.clear());
    let cancelled: Vec<RunContextMenuCallback> = PENDING_CONTEXT_MENUS
        .with_borrow_mut(|pending| pending.drain().map(|(_, (_, cb, _))| cb).collect());
    for cb in cancelled {
        cb.cancel();
    }
}

/// Completes or cancels a pending off-screen context menu callback, validating `command_id`
/// against the enabled items serialized for that menu.
pub fn select_context_menu(tab: &str, request_id: u64, command_id: Option<i32>) {
    let entry = PENDING_CONTEXT_MENUS.with_borrow_mut(|pending| {
        let matches = pending
            .get(&request_id)
            .is_some_and(|(owner, _, _)| owner == tab);
        if matches {
            pending
                .remove(&request_id)
                .map(|(_, cb, allowed)| (cb, allowed))
        } else {
            None
        }
    });
    let Some((callback, allowed_ids)) = entry else {
        return;
    };
    match command_id {
        Some(id) if allowed_ids.contains(&id) => callback.cont(id, EventFlags::default()),
        _ => callback.cancel(),
    }
}

wrap_context_menu_handler! {
    pub struct OsrContextMenuHandler;

    impl ContextMenuHandler {
        fn run_context_menu(
            &self,
            browser: Option<&mut Browser>,
            _frame: Option<&mut Frame>,
            params: Option<&mut ContextMenuParams>,
            model: Option<&mut MenuModel>,
            callback: Option<&mut RunContextMenuCallback>,
        ) -> ::std::os::raw::c_int {
            let (Some(browser), Some(params), Some(model), Some(callback)) =
                (browser, params, model, callback)
            else {
                return 0;
            };
            let Some(Key::Tab(tab)) = key_of(browser) else {
                return 0;
            };
            let mut total_items = 0;
            let mut allowed_command_ids = std::collections::HashSet::new();
            let items = serialize_menu_model(model, 0, &mut total_items, &mut allowed_command_ids);
            if !has_clickable_item(&items) {
                callback.cancel();
                return 1;
            }
            let Ok(payload_json) = serde_json::to_string(&items) else {
                callback.cancel();
                return 1;
            };
            if !ferryx_browser_engine_protocol::osr_context_menu_fits(&payload_json) {
                callback.cancel();
                return 1;
            }
            let request_id = NEXT_CONTEXT_MENU_ID.with(|cell| {
                let id = cell.get();
                cell.set(id.wrapping_add(1).max(1));
                id
            });
            cancel_pending_context_menus(&tab, true);
            PENDING_CONTEXT_MENUS.with_borrow_mut(|pending| {
                pending.insert(request_id, (tab.clone(), callback.clone(), allowed_command_ids));
            });
            emit(Event::OsrContextMenu {
                tab,
                request_id,
                x: params.xcoord(),
                y: params.ycoord(),
                payload_json,
            });
            1
        }

        fn on_context_menu_dismissed(
            &self,
            browser: Option<&mut Browser>,
            _frame: Option<&mut Frame>,
        ) {
            if let Some(browser) = browser
                && let Some(Key::Tab(tab)) = key_of(browser)
            {
                drop_pending_context_menus(&tab);
            }
        }
    }
}

/// Whether `pane` paints off screen.
pub fn is_offscreen(pane: &Pane) -> bool {
    matches!(pane.surface, Surface::Offscreen(_))
}

/// Gives the adopted popup its tab (`adopt` moved its pane into [`TABS`]).
pub fn adopt_pane(tab: &str) {
    if with_pane(&Key::Tab(tab.to_string()), |pane| is_offscreen(pane)).unwrap_or(false) {
        adopted(tab);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn r(x: i32, y: i32, width: i32, height: i32) -> WireRect {
        WireRect {
            x,
            y,
            width,
            height,
        }
    }

    #[test]
    fn only_the_damaged_rows_are_copied() {
        // A 4x3 image of distinct pixels copied into a zeroed one through a 2x2 rectangle.
        let source: Vec<u8> = (0..4 * 3 * 4).map(|i| i as u8).collect();
        let mut target = vec![0u8; source.len()];
        copy_rects(&mut target, &source, 16, 16, &[r(1, 1, 2, 2)]);
        for y in 0..3 {
            for x in 0..4 {
                let at = y * 16 + x * 4;
                let inside = (1..3).contains(&x) && (1..3).contains(&y);
                assert_eq!(
                    target[at..at + 4] == source[at..at + 4],
                    inside,
                    "pixel {x},{y}"
                );
            }
        }
    }

    #[test]
    fn a_wider_slot_stride_keeps_rows_apart() {
        let source: Vec<u8> = (0..2 * 2 * 4).map(|i| i as u8 + 1).collect();
        let mut target = vec![0u8; 12 * 2];
        copy_rects(&mut target, &source, 12, 8, &[r(0, 0, 2, 2)]);
        assert_eq!(&target[0..8], &source[0..8]);
        assert_eq!(&target[8..12], &[0, 0, 0, 0]);
        assert_eq!(&target[12..20], &source[8..16]);
    }

    #[test]
    fn a_popup_is_drawn_only_where_the_copy_and_the_popup_overlap() {
        let popup = Popup {
            rect: r(1, 1, 2, 2),
            pixels: vec![9u8; 2 * 2 * 4],
            width: 2,
            height: 2,
        };
        let mut target = vec![0u8; 4 * 4 * 4];
        composite_popup(&mut target, 16, 4, 4, &popup, &[r(0, 0, 2, 4)]);
        let pixel = |x: usize, y: usize| target[y * 16 + x * 4];
        assert_eq!(pixel(1, 1), 9);
        assert_eq!(pixel(1, 2), 9);
        assert_eq!(pixel(2, 1), 0, "outside the copied rectangle");
        assert_eq!(pixel(0, 0), 0, "outside the popup");
    }

    #[test]
    fn cursor_names_are_valid_on_the_wire() {
        for cursor in [
            CursorType::POINTER,
            CursorType::HAND,
            CursorType::IBEAM,
            CursorType::EASTWESTRESIZE,
            CursorType::NONE,
        ] {
            assert!(wire::is_cursor_name(cursor_name(cursor)), "{cursor:?}");
        }
    }

    #[test]
    fn mnemonic_ampersands_are_stripped_while_escaped_ampersands_stay() {
        assert_eq!(strip_mnemonic_ampersands("&Copy"), "Copy");
        assert_eq!(strip_mnemonic_ampersands("Save &As..."), "Save As...");
        assert_eq!(
            strip_mnemonic_ampersands("Find && Replace"),
            "Find & Replace"
        );
        assert_eq!(strip_mnemonic_ampersands("Cut"), "Cut");
    }
}
