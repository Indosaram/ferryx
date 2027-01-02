//! Dynamic X11 / headless Xvfb capture and XTest input fallback for Linux hosts
//! without a Wayland compositor or `/dev/uinput`. Loaded via `libloading` so the
//! binary has zero compile-time X11 C-library link dependencies.

use std::ffi::{c_char, c_int, c_uint, c_ulong, CStr, CString};
use std::io;
use std::ops::RangeInclusive;
use std::os::fd::OwnedFd;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::{mpsc, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

use ferryx_rd_proto::{InputEvent as WireInputEvent, InputEventType};
use rustix::event::{poll, PollFd, PollFlags, Timespec};
use rustix::process::{pidfd_open, pidfd_send_signal, Pid, PidfdFlags, Signal};

use crate::inject_linux::{
    clipboard_paste_fallback, decode_utf16_unit, flushes_pending_text, inject_unicode_text_with,
    inject_x11_unicode_for_display, macos_keycode_to_evdev, map_normalized_to_output,
    text_input_route, OutputGeometry, TextInputRoute, UnicodeBatch, UnicodeWorker,
};
use crate::modifier_keys::{is_modifier_key, KeyAction, ModifierKeys};
use crate::session::{linux_capture_pipeline, native_pipeline, LinuxRawFrame};

const ZPIXMAP: c_int = 2;
const ALL_PLANES: c_ulong = !0;
const CURRENT_TIME: c_ulong = 0;

#[repr(C)]
struct XImageFuncs {
    create_image: Option<unsafe extern "C" fn()>,
    destroy_image: Option<unsafe extern "C" fn(*mut XImage) -> c_int>,
    get_pixel: Option<unsafe extern "C" fn()>,
    put_pixel: Option<unsafe extern "C" fn()>,
    sub_image: Option<unsafe extern "C" fn()>,
    add_pixel: Option<unsafe extern "C" fn()>,
}

#[repr(C)]
struct XImage {
    width: c_int,
    height: c_int,
    xoffset: c_int,
    format: c_int,
    data: *mut c_char,
    byte_order: c_int,
    bitmap_unit: c_int,
    bitmap_bit_order: c_int,
    bitmap_pad: c_int,
    depth: c_int,
    bytes_per_line: c_int,
    bits_per_pixel: c_int,
    red_mask: c_ulong,
    green_mask: c_ulong,
    blue_mask: c_ulong,
    obdata: *mut std::ffi::c_void,
    f: XImageFuncs,
}

type DisplayPtr = *mut std::ffi::c_void;
type Window = c_ulong;

struct X11Lib {
    _lib: libloading::Library,
    open_display: unsafe extern "C" fn(*const c_char) -> DisplayPtr,
    close_display: unsafe extern "C" fn(DisplayPtr) -> c_int,
    default_screen: unsafe extern "C" fn(DisplayPtr) -> c_int,
    default_root_window: unsafe extern "C" fn(DisplayPtr) -> Window,
    display_width: unsafe extern "C" fn(DisplayPtr, c_int) -> c_int,
    display_height: unsafe extern "C" fn(DisplayPtr, c_int) -> c_int,
    get_image: unsafe extern "C" fn(
        DisplayPtr,
        Window,
        c_int,
        c_int,
        c_uint,
        c_uint,
        c_ulong,
        c_int,
    ) -> *mut XImage,
    flush: unsafe extern "C" fn(DisplayPtr) -> c_int,
}

struct XTestLib {
    _lib: libloading::Library,
    fake_motion_event: unsafe extern "C" fn(DisplayPtr, c_int, c_int, c_int, c_ulong) -> c_int,
    fake_button_event: unsafe extern "C" fn(DisplayPtr, c_uint, c_int, c_ulong) -> c_int,
    fake_key_event: unsafe extern "C" fn(DisplayPtr, c_uint, c_int, c_ulong) -> c_int,
}

unsafe impl Send for X11Lib {}
unsafe impl Sync for X11Lib {}
unsafe impl Send for XTestLib {}
unsafe impl Sync for XTestLib {}

impl X11Lib {
    fn load() -> Result<&'static Self, String> {
        static LIB: OnceLock<Result<X11Lib, String>> = OnceLock::new();
        LIB.get_or_init(|| unsafe {
            let lib = libloading::Library::new("libX11.so.6")
                .map_err(|e| format!("failed to load libX11.so.6: {e}"))?;
            // Every session's input worker and the capture thread open their own
            // Display, and libXext keeps process-wide per-extension display lists
            // that XOpenDisplay/XCloseDisplay mutate. Without XInitThreads its locks
            // are no-ops, so concurrent sessions walk freed list nodes. It has to
            // precede every other Xlib call, which this initializer guarantees.
            let init_threads = *lib
                .get::<unsafe extern "C" fn() -> c_int>(b"XInitThreads\0")
                .map_err(|e| format!("XInitThreads missing: {e}"))?;
            if init_threads() == 0 {
                return Err("libX11.so.6 has no thread support".to_owned());
            }
            let open_display = *lib
                .get::<unsafe extern "C" fn(*const c_char) -> DisplayPtr>(b"XOpenDisplay\0")
                .map_err(|e| format!("XOpenDisplay missing: {e}"))?;
            let close_display = *lib
                .get::<unsafe extern "C" fn(DisplayPtr) -> c_int>(b"XCloseDisplay\0")
                .map_err(|e| format!("XCloseDisplay missing: {e}"))?;
            let default_screen = *lib
                .get::<unsafe extern "C" fn(DisplayPtr) -> c_int>(b"XDefaultScreen\0")
                .map_err(|e| format!("XDefaultScreen missing: {e}"))?;
            let default_root_window = *lib
                .get::<unsafe extern "C" fn(DisplayPtr) -> Window>(b"XDefaultRootWindow\0")
                .map_err(|e| format!("XDefaultRootWindow missing: {e}"))?;
            let display_width = *lib
                .get::<unsafe extern "C" fn(DisplayPtr, c_int) -> c_int>(b"XDisplayWidth\0")
                .map_err(|e| format!("XDisplayWidth missing: {e}"))?;
            let display_height = *lib
                .get::<unsafe extern "C" fn(DisplayPtr, c_int) -> c_int>(b"XDisplayHeight\0")
                .map_err(|e| format!("XDisplayHeight missing: {e}"))?;
            let get_image = *lib
                .get::<unsafe extern "C" fn(
                    DisplayPtr,
                    Window,
                    c_int,
                    c_int,
                    c_uint,
                    c_uint,
                    c_ulong,
                    c_int,
                ) -> *mut XImage>(b"XGetImage\0")
                .map_err(|e| format!("XGetImage missing: {e}"))?;
            let flush = *lib
                .get::<unsafe extern "C" fn(DisplayPtr) -> c_int>(b"XFlush\0")
                .map_err(|e| format!("XFlush missing: {e}"))?;
            Ok(Self {
                _lib: lib,
                open_display,
                close_display,
                default_screen,
                default_root_window,
                display_width,
                display_height,
                get_image,
                flush,
            })
        })
        .as_ref()
        .map_err(Clone::clone)
    }
}

impl XTestLib {
    fn load() -> Result<&'static Self, String> {
        static LIB: OnceLock<Result<XTestLib, String>> = OnceLock::new();
        LIB.get_or_init(|| unsafe {
            let lib = libloading::Library::new("libXtst.so.6")
                .map_err(|e| format!("failed to load libXtst.so.6: {e}"))?;
            let fake_motion_event = *lib
                .get::<unsafe extern "C" fn(DisplayPtr, c_int, c_int, c_int, c_ulong) -> c_int>(
                    b"XTestFakeMotionEvent\0",
                )
                .map_err(|e| format!("XTestFakeMotionEvent missing: {e}"))?;
            let fake_button_event = *lib
                .get::<unsafe extern "C" fn(DisplayPtr, c_uint, c_int, c_ulong) -> c_int>(
                    b"XTestFakeButtonEvent\0",
                )
                .map_err(|e| format!("XTestFakeButtonEvent missing: {e}"))?;
            let fake_key_event = *lib
                .get::<unsafe extern "C" fn(DisplayPtr, c_uint, c_int, c_ulong) -> c_int>(
                    b"XTestFakeKeyEvent\0",
                )
                .map_err(|e| format!("XTestFakeKeyEvent missing: {e}"))?;
            Ok(Self {
                _lib: lib,
                fake_motion_event,
                fake_button_event,
                fake_key_event,
            })
        })
        .as_ref()
        .map_err(Clone::clone)
    }
}

struct ManagedXvfb {
    display_name: CString,
    /// Xvfb first, then the programs started on it.
    children: Vec<Child>,
    /// Ends the thread that started them, which has to outlive them (`end_with_owner`).
    _keeper: mpsc::Sender<()>,
}

impl ManagedXvfb {
    fn start(lib: &'static X11Lib, numbers: RangeInclusive<u32>) -> Result<Self, String> {
        let (started_tx, started_rx) = mpsc::channel();
        let (keeper, released) = mpsc::channel();
        std::thread::Builder::new()
            .name("ferryx-rd-xvfb".into())
            .spawn(move || {
                let started = start_managed_xvfb(lib, numbers).map(|(display_name, server)| {
                    let mut children = vec![server];
                    children.extend(spawn_optional_desktop_apps(&display_name.to_string_lossy()));
                    (display_name, children)
                });
                let _ = started_tx.send(started);
                let _ = released.recv();
            })
            .map_err(|e| format!("failed to start the Xvfb thread: {e}"))?;
        let (display_name, children) = started_rx
            .recv()
            .map_err(|_| "the Xvfb thread ended early".to_owned())??;
        Ok(Self {
            display_name,
            children,
            _keeper: keeper,
        })
    }

    fn is_running(&mut self) -> bool {
        matches!(self.children[0].try_wait(), Ok(None))
    }
}

impl Drop for ManagedXvfb {
    fn drop(&mut self) {
        for child in self.children.iter_mut().rev() {
            end_child(child);
        }
    }
}

/// Has the kernel end the child when the thread that starts it ends, which a daemon that exits,
/// crashes or is killed cannot avoid. The signal follows the thread, not the process.
fn end_with_owner(command: &mut Command) {
    let owner = rustix::process::getpid();
    // SAFETY: the closure makes two system calls and allocates nothing.
    unsafe {
        command.pre_exec(move || {
            rustix::process::set_parent_process_death_signal(Some(Signal::TERM))?;
            if rustix::process::getppid() != Some(owner) {
                return Err(io::Error::from_raw_os_error(libc::ESRCH));
            }
            Ok(())
        });
    }
}

fn exits_within(process: &OwnedFd, seconds: i64) -> bool {
    let timeout = Timespec {
        tv_sec: seconds,
        tv_nsec: 0,
    };
    let mut fds = [PollFd::new(process, PollFlags::IN)];
    rustix::io::retry_on_intr(|| poll(&mut fds, Some(&timeout))).is_ok_and(|ready| ready > 0)
}

/// SIGTERM first: an X server removes its lock and socket on it.
fn end_process(process: &OwnedFd) {
    for signal in [Signal::TERM, Signal::KILL] {
        if pidfd_send_signal(process, signal).is_err() || exits_within(process, 2) {
            return;
        }
    }
}

fn end_child(child: &mut Child) {
    // A reaped child's pid may already name another process.
    if matches!(child.try_wait(), Ok(Some(_))) {
        return;
    }
    match pidfd_open(Pid::from_child(child), PidfdFlags::empty()) {
        Ok(process) => end_process(&process),
        // Linux before 5.3 has no pidfd.
        Err(_) => {
            let _ = child.kill();
        }
    }
    let _ = child.wait();
}

/// `-noreset`: the host opens short-lived probe connections, and without it Xvfb resets when the
/// last one leaves and refuses the next, which failed the session that was starting.
const MANAGED_XVFB_ARGS: [&str; 7] = [
    "-noreset",
    "-screen",
    "0",
    "1280x800x24",
    "-nolisten",
    "tcp",
    "-ac",
];

/// In the environment of every Xvfb this host starts, to recognise one left behind.
const MANAGED_XVFB_MARKER: (&str, &str) = ("FERRYX_RD_XVFB", "1");

/// This process's Xvfb, started on first use and stopped with the last lease. Host servers hold
/// one so the desktop outlives a guest's reconnect. X connections hold one because Xlib exits
/// the whole process when a server goes away under an open connection.
struct ManagedDisplay {
    numbers: RangeInclusive<u32>,
    state: Mutex<ManagedState>,
}

struct ManagedState {
    leases: usize,
    server: Option<ManagedXvfb>,
}

static MANAGED_DISPLAY: ManagedDisplay = ManagedDisplay::new(MANAGED_DISPLAY_NUMBERS);

impl ManagedDisplay {
    const fn new(numbers: RangeInclusive<u32>) -> Self {
        Self {
            numbers,
            state: Mutex::new(ManagedState {
                leases: 0,
                server: None,
            }),
        }
    }

    fn state(&self) -> MutexGuard<'_, ManagedState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn lease(&'static self) -> DisplayLease {
        self.state().leases += 1;
        DisplayLease(self)
    }

    fn ensure(&'static self, lib: &'static X11Lib) -> Result<(CString, DisplayLease), String> {
        let mut state = self.state();
        if let Some(server) = state.server.as_mut() {
            if server.is_running() && can_open_display(lib, &server.display_name) {
                let display_name = server.display_name.clone();
                state.leases += 1;
                return Ok((display_name, DisplayLease(self)));
            }
            state.server = None;
        }
        end_leftover_servers(self.numbers.clone());
        let server = ManagedXvfb::start(lib, self.numbers.clone())?;
        let display_name = server.display_name.clone();
        state.server = Some(server);
        state.leases += 1;
        Ok((display_name, DisplayLease(self)))
    }
}

/// Keeps the managed Xvfb running. Never drop one while holding `xlib_lock`.
pub(crate) struct DisplayLease(&'static ManagedDisplay);

impl DisplayLease {
    /// Gives the lease up without stopping the server, for the host that is about to start.
    fn hand_over(self) {
        self.0.state().leases -= 1;
        std::mem::forget(self);
    }
}

impl Drop for DisplayLease {
    fn drop(&mut self) {
        let mut state = self.0.state();
        state.leases -= 1;
        if state.leases == 0 {
            state.server = None;
        }
    }
}

pub(crate) fn lease_managed_display() -> DisplayLease {
    MANAGED_DISPLAY.lease()
}

/// What /proc tells about the process that holds a display number.
struct ServerFacts {
    uid: u32,
    orphaned: bool,
    marked: bool,
    stderr_is_null: bool,
    cmdline: Vec<u8>,
}

impl ServerFacts {
    fn read(pid: Pid) -> Option<Self> {
        let proc = format!("/proc/{}", pid.as_raw_nonzero());
        let status = std::fs::read_to_string(format!("{proc}/status")).ok()?;
        let id = |field: &str| -> Option<u32> {
            let line = status.lines().find_map(|line| line.strip_prefix(field))?;
            line.split_whitespace().next()?.parse().ok()
        };
        let parent = id("PPid:")?;
        // Builds before the marker: the daemon's own systemd unit still holds what it started.
        let in_daemon_unit = || {
            std::fs::read_to_string(format!("{proc}/cgroup")).is_ok_and(|cgroup| {
                cgroup.lines().any(|line| {
                    let unit = line.rsplit('/').next().unwrap_or_default();
                    unit.starts_with("ferryx") && unit.ends_with(".service")
                })
            })
        };
        let (name, value) = MANAGED_XVFB_MARKER;
        let marker = format!("{name}={value}");
        let environment = std::fs::read(format!("{proc}/environ")).ok()?;
        Some(Self {
            uid: id("Uid:")?,
            orphaned: parent == 1
                || std::fs::read_to_string(format!("/proc/{parent}/comm"))
                    .is_ok_and(|name| name.trim_end() == "systemd"),
            marked: environment
                .split(|byte| *byte == 0)
                .any(|entry| entry == marker.as_bytes())
                || in_daemon_unit(),
            stderr_is_null: std::fs::read_link(format!("{proc}/fd/2"))
                .is_ok_and(|target| target == Path::new("/dev/null")),
            cmdline: std::fs::read(format!("{proc}/cmdline")).ok()?,
        })
    }

    /// Whether this is a managed Xvfb whose daemon is gone. Every fact has to agree: a server of
    /// another user, of a running daemon or started by anyone else stays.
    fn is_leftover(&self, number: u32, uid: u32) -> bool {
        let command = |args: &[&str]| {
            let mut command = format!("Xvfb\0:{number}\0").into_bytes();
            for arg in args {
                command.extend_from_slice(arg.as_bytes());
                command.push(0);
            }
            command
        };
        self.uid == uid
            && self.orphaned
            && self.marked
            && self.stderr_is_null
            // The first builds started it without `-noreset`.
            && (self.cmdline == command(&MANAGED_XVFB_ARGS)
                || self.cmdline == command(&MANAGED_XVFB_ARGS[1..]))
    }
}

/// Ends the servers earlier daemons of this user left running. Their window manager and terminal
/// are X clients and end with them.
fn end_leftover_servers(numbers: RangeInclusive<u32>) {
    let uid = rustix::process::getuid().as_raw();
    for number in numbers {
        let Some(pid) = display_owner(number)
            .and_then(|pid| i32::try_from(pid).ok())
            .and_then(Pid::from_raw)
        else {
            continue;
        };
        // Opened before the facts are read, so a reused pid is never signalled.
        let Ok(process) = pidfd_open(pid, PidfdFlags::empty()) else {
            continue;
        };
        if ServerFacts::read(pid).is_some_and(|facts| facts.is_leftover(number, uid)) {
            tracing::info!(number, "ending an Xvfb an earlier daemon left running");
            end_process(&process);
        }
    }
}

/// Serializes every Xlib and XTest call in the process. XInitThreads is not enough on
/// libX11 < 1.8: concurrent XOpenDisplay/XCloseDisplay and XTest calls on separate
/// Displays still corrupt libXext's per-extension display list (SIGSEGV in
/// XextFindDisplay under XextAddDisplay, glibc heap aborts on thread exit). This module
/// is the only in-process Xlib user, so one lock around each call removes the race on
/// every libX11 version. Never hold it across `ensure_display`, which takes
/// the `MANAGED_DISPLAY` lock first.
fn xlib_lock() -> MutexGuard<'static, ()> {
    static LOCK: Mutex<()> = Mutex::new(());
    LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn can_open_display(lib: &X11Lib, display: &CStr) -> bool {
    let _xlib = xlib_lock();
    let ptr = unsafe { (lib.open_display)(display.as_ptr()) };
    if ptr.is_null() {
        return false;
    }
    unsafe {
        (lib.close_display)(ptr);
    }
    true
}

const MANAGED_DISPLAY_NUMBERS: RangeInclusive<u32> = 99..=199;

fn display_socket_exists(number: u32) -> bool {
    Path::new(&format!("/tmp/.X11-unix/X{number}")).exists()
}

/// The process that holds an X display number, from the lock file every X server takes.
fn display_owner(number: u32) -> Option<u32> {
    let lock = std::fs::read_to_string(format!("/tmp/.X{number}-lock")).ok()?;
    lock.trim().parse().ok()
}

/// Starts Xvfb on the first of `numbers` it can claim. Another process can take a number between
/// the socket check and our server's lock, so losing one moves on to the next, and a display
/// counts as ready only when its lock names our child, not the server that won it. The server ends
/// with the calling thread.
fn start_managed_xvfb(
    lib: &X11Lib,
    numbers: RangeInclusive<u32>,
) -> Result<(CString, Child), String> {
    'numbers: for number in numbers.clone() {
        if display_socket_exists(number) {
            continue;
        }
        let display_str = format!(":{number}");
        let display_name = CString::new(display_str.as_str()).map_err(|e| e.to_string())?;
        let mut command = Command::new("Xvfb");
        command
            .arg(&display_str)
            .args(MANAGED_XVFB_ARGS)
            .env(MANAGED_XVFB_MARKER.0, MANAGED_XVFB_MARKER.1)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        end_with_owner(&mut command);
        let mut child = command
            .spawn()
            .map_err(|e| format!("failed to launch Xvfb on {display_str}: {e}"))?;
        let pid = child.id();

        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            if let Ok(Some(status)) = child.try_wait() {
                let owner = display_owner(number);
                if owner.map_or(display_socket_exists(number), |owner| owner != pid) {
                    continue 'numbers;
                }
                return Err(format!("Xvfb exited early with status {status}"));
            }
            if display_owner(number) == Some(pid) && can_open_display(lib, &display_name) {
                return Ok((display_name, child));
            }
            std::thread::sleep(Duration::from_millis(40));
        }

        end_child(&mut child);
        return Err(format!("timed out waiting for Xvfb on {display_str}"));
    }
    Err(format!(
        "no free X11 display number (:{}..:{})",
        numbers.start(),
        numbers.end()
    ))
}

fn spawn_optional_desktop_apps(display_str: &str) -> Vec<Child> {
    let mut children = Vec::new();
    for (bin, args) in [
        ("openbox", &[][..]),
        ("xterm", &["-fa", "Monospace", "-fs", "12"][..]),
    ] {
        let mut command = Command::new(bin);
        command
            .args(args)
            .env("DISPLAY", display_str)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        end_with_owner(&mut command);
        if let Ok(child) = command.spawn() {
            children.push(child);
        }
    }
    children
}

fn ensure_display() -> Result<(CString, DisplayLease), String> {
    let lib = X11Lib::load()?;
    if let Some(raw) = std::env::var_os("DISPLAY") {
        let s = raw.to_string_lossy();
        if !s.trim().is_empty() {
            if let Ok(c) = CString::new(s.as_ref()) {
                if can_open_display(lib, &c) {
                    return Ok((c, MANAGED_DISPLAY.lease()));
                }
            }
        }
    }

    MANAGED_DISPLAY.ensure(lib)
}

pub fn is_x11_or_xvfb_capable() -> bool {
    let Ok(lib) = X11Lib::load() else {
        return false;
    };
    if let Some(raw) = std::env::var_os("DISPLAY") {
        let s = raw.to_string_lossy();
        if !s.trim().is_empty() {
            if let Ok(c) = CString::new(s.as_ref()) {
                if can_open_display(lib, &c) {
                    return true;
                }
            }
        }
    }
    if XTestLib::load().is_err() {
        return false;
    }
    Command::new("Xvfb")
        .arg("-help")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok()
}

pub fn probe_display() -> Result<(u32, u32), String> {
    let lib = X11Lib::load()?;
    let (display_name, lease) = ensure_display()?;
    let xlib = xlib_lock();
    let display = unsafe { (lib.open_display)(display_name.as_ptr()) };
    if display.is_null() {
        return Err("XOpenDisplay returned null".into());
    }
    let screen = unsafe { (lib.default_screen)(display) };
    let width = unsafe { (lib.display_width)(display, screen) };
    let height = unsafe { (lib.display_height)(display, screen) };
    unsafe {
        (lib.close_display)(display);
    }
    drop(xlib);
    lease.hand_over();
    if width <= 0 || height <= 0 {
        return Err(format!("invalid X11 screen dimensions {width}x{height}"));
    }
    Ok(((width as u32) & !1, (height as u32) & !1))
}

pub(crate) fn run_x11(
    handoff: &native_pipeline::Handoff<LinuxRawFrame>,
    fps: u32,
    scale_permille: u16,
) -> Result<(), String> {
    let lib = X11Lib::load()?;
    let (display_name, _lease) = ensure_display()?;
    let display = {
        let _xlib = xlib_lock();
        unsafe { (lib.open_display)(display_name.as_ptr()) }
    };
    if display.is_null() {
        return Err("XOpenDisplay returned null".into());
    }
    struct DisplayGuard {
        lib: &'static X11Lib,
        display: DisplayPtr,
    }
    impl Drop for DisplayGuard {
        fn drop(&mut self) {
            let _xlib = xlib_lock();
            unsafe {
                (self.lib.close_display)(self.display);
            }
        }
    }
    let _guard = DisplayGuard { lib, display };

    let (screen, root) = {
        let _xlib = xlib_lock();
        unsafe {
            (
                (lib.default_screen)(display),
                (lib.default_root_window)(display),
            )
        }
    };
    let interval = Duration::from_micros(1_000_000 / u64::from(fps.max(1)));
    let mut publisher = linux_capture_pipeline::Publisher::new(scale_permille);

    while !handoff.is_stopped() {
        let started = Instant::now();
        let xlib = xlib_lock();
        let width = (unsafe { (lib.display_width)(display, screen) }).max(0) as u32 & !1;
        let height = (unsafe { (lib.display_height)(display, screen) }).max(0) as u32 & !1;
        if width < 2 || height < 2 {
            return Err("invalid X11 root dimensions".into());
        }
        let img = unsafe {
            (lib.get_image)(
                display,
                root,
                0,
                0,
                width as c_uint,
                height as c_uint,
                ALL_PLANES,
                ZPIXMAP,
            )
        };
        drop(xlib);
        if img.is_null() {
            return Err("XGetImage returned null".into());
        }
        let frame = unsafe {
            let ximg = &*img;
            let bpp = ximg.bits_per_pixel;
            let src_stride = ximg.bytes_per_line as usize;
            let row_bytes = width as usize * 4;
            let total_bytes = row_bytes * height as usize;
            let mut bgra = crate::buffer_pool::bgra_buffer_pool().checkout(total_bytes);
            if bpp == 32 && !ximg.data.is_null() {
                let src = std::slice::from_raw_parts(
                    ximg.data as *const u8,
                    src_stride * height as usize,
                );
                if src_stride == row_bytes {
                    bgra.extend_from_slice(&src[..total_bytes]);
                } else {
                    for y in 0..height as usize {
                        let s = &src[y * src_stride..y * src_stride + row_bytes];
                        bgra.extend_from_slice(s);
                    }
                }
            } else if bpp == 24 && !ximg.data.is_null() {
                let src = std::slice::from_raw_parts(
                    ximg.data as *const u8,
                    src_stride * height as usize,
                );
                for y in 0..height as usize {
                    let s = &src[y * src_stride..y * src_stride + width as usize * 3];
                    for sx in s.chunks_exact(3) {
                        bgra.extend_from_slice(&[sx[0], sx[1], sx[2], 0xFF]);
                    }
                }
            } else {
                bgra.resize(total_bytes, 0);
            }
            if let Some(destroy) = ximg.f.destroy_image {
                let _xlib = xlib_lock();
                destroy(img);
            }
            crate::capture_linux::CapturedFrame {
                bgra,
                width,
                height,
                stride: row_bytes as u32,
                // XGetImage reports no damage; the publisher compares pixels instead.
                damage: Vec::new(),
                presentation_time_ns: 0,
            }
        };
        publisher.captured(handoff, frame, Instant::now());
        handoff.pace_until(started + interval);
    }

    Ok(())
}

pub struct X11InputInjector {
    x11: &'static X11Lib,
    xtest: &'static XTestLib,
    display: DisplayPtr,
    display_name: std::ffi::OsString,
    geometry: OutputGeometry,
    modifiers: ModifierKeys,
    held_keys: std::collections::HashSet<u16>,
    pending_surrogate: Option<u16>,
    unicode_batch: UnicodeBatch,
    unicode_worker: UnicodeWorker,
    /// Sub-notch wheel pixels carried to the next event, per axis.
    wheel_remainder: (f32, f32),
    _lease: DisplayLease,
}

unsafe impl Send for X11InputInjector {}

/// Browser pixels per X11 wheel click, matching the Windows host's notch size.
const X11_PIXELS_PER_NOTCH: f32 = 100.0;

/// Converts wire wheel pixels to whole X11 notches, keeping the sub-notch
/// remainder so slow trackpad scrolling still accumulates into clicks.
fn x11_wheel_notches(remainder: &mut (f32, f32), dx: f32, dy: f32) -> (i32, i32) {
    let axis = |carried: &mut f32, pixels: f32| {
        if (*carried > 0.0 && pixels < 0.0) || (*carried < 0.0 && pixels > 0.0) {
            *carried = 0.0;
        }
        let total = *carried + pixels;
        let notches = (total / X11_PIXELS_PER_NOTCH).trunc();
        *carried = total - notches * X11_PIXELS_PER_NOTCH;
        notches as i32
    };
    let x = axis(&mut remainder.0, dx);
    let y = axis(&mut remainder.1, dy);
    (x, y)
}

fn x11_discrete_axis(pixels: f32) -> i32 {
    if !pixels.is_finite() || pixels == 0.0 {
        return 0;
    }
    let notches = (pixels / X11_PIXELS_PER_NOTCH).round() as i32;
    if notches == 0 {
        pixels.signum() as i32
    } else {
        notches.clamp(-10, 10)
    }
}

fn x11_wheel_notches_for_unit(
    remainder: &mut (f32, f32),
    dx: f32,
    dy: f32,
    discrete: bool,
) -> (i32, i32) {
    if discrete {
        (x11_discrete_axis(dx), x11_discrete_axis(dy))
    } else {
        x11_wheel_notches(remainder, dx, dy)
    }
}

impl Drop for X11InputInjector {
    fn drop(&mut self) {
        let _ = self.unicode_batch.take_pending();
        self.pending_surrogate = None;
        if !self.display.is_null() {
            let _xlib = xlib_lock();
            unsafe {
                (self.x11.close_display)(self.display);
            }
        }
    }
}

impl X11InputInjector {
    pub fn new(geometry: OutputGeometry) -> io::Result<Self> {
        let x11 = X11Lib::load().map_err(io::Error::other)?;
        let xtest = XTestLib::load().map_err(io::Error::other)?;
        let (display_name, lease) = ensure_display().map_err(io::Error::other)?;
        let display = {
            let _xlib = xlib_lock();
            unsafe { (x11.open_display)(display_name.as_ptr()) }
        };
        if display.is_null() {
            return Err(io::Error::other("XOpenDisplay returned null"));
        }
        let worker_display: std::ffi::OsString =
            std::os::unix::ffi::OsStringExt::from_vec(display_name.as_bytes().to_vec());
        let saved_display = worker_display.clone();
        Ok(Self {
            x11,
            xtest,
            display,
            display_name: saved_display,
            geometry,
            modifiers: ModifierKeys::default(),
            held_keys: std::collections::HashSet::new(),
            pending_surrogate: None,
            unicode_batch: UnicodeBatch::default(),
            unicode_worker: UnicodeWorker::spawn(move |text| {
                inject_x11_unicode_for_display(Some(worker_display.as_os_str()), text)
            }),
            wheel_remainder: (0.0, 0.0),
            _lease: lease,
        })
    }

    fn inject_ctrl_v(&self) -> io::Result<()> {
        let held_mods: Vec<u16> = self.modifiers.held_keys().to_vec();
        if !held_mods.is_empty() {
            let releases: Vec<KeyAction> =
                held_mods.iter().copied().map(KeyAction::Release).collect();
            self.apply_modifiers(&releases);
        }
        self.fake_key_evdev(evdev::KeyCode::KEY_LEFTCTRL.code(), true);
        self.fake_key_evdev(evdev::KeyCode::KEY_V.code(), true);
        self.fake_key_evdev(evdev::KeyCode::KEY_V.code(), false);
        self.fake_key_evdev(evdev::KeyCode::KEY_LEFTCTRL.code(), false);
        if !held_mods.is_empty() {
            let presses: Vec<KeyAction> = held_mods.into_iter().map(KeyAction::Press).collect();
            self.apply_modifiers(&presses);
        }
        {
            let _xlib = xlib_lock();
            unsafe {
                (self.x11.flush)(self.display);
            }
        }
        Ok(())
    }

    /// Injects bulk UTF-8 Unicode text whole via `xdotool type --clearmodifiers
    /// --delay 12`, falling back to X11 clipboard-save -> write -> Ctrl+V -> restore.
    pub fn inject_unicode_text(&mut self, text: &str) -> io::Result<()> {
        self.flush_pending_text();
        self.unicode_worker.wait_idle();
        self.pending_surrogate = None;
        let display_name = self.display_name.clone();
        inject_unicode_text_with(
            text,
            |whole| inject_x11_unicode_for_display(Some(display_name.as_os_str()), whole),
            |whole| {
                clipboard_paste_fallback(
                    crate::clipboard_linux::ClipboardBackend::X11,
                    Some(display_name.as_os_str()),
                    whole,
                    || self.inject_ctrl_v(),
                )
            },
        )
    }

    pub fn update_geometry(&mut self, geometry: OutputGeometry) {
        self.geometry = geometry;
    }

    /// Flush coalesced non-ASCII text once the idle batch window has elapsed.
    pub fn flush_idle_text(&mut self, now: Instant) {
        if let Some(text) = self.unicode_batch.take_if_idle(now) {
            self.unicode_worker.submit(text);
        }
    }

    fn flush_pending_text(&mut self) {
        if let Some(text) = self.unicode_batch.take_pending() {
            self.unicode_worker.submit(text);
        }
    }

    fn fake_key_evdev(&self, evdev_code: u16, down: bool) {
        let x11_keycode = c_uint::from(evdev_code) + 8;
        let _xlib = xlib_lock();
        unsafe {
            (self.xtest.fake_key_event)(
                self.display,
                x11_keycode,
                if down { 1 } else { 0 },
                CURRENT_TIME,
            );
        }
    }

    fn apply_modifiers(&self, actions: &[KeyAction]) {
        for action in actions {
            let (key_code, phases): (u16, &[bool]) = match action {
                KeyAction::Press(key) => (*key, &[true]),
                KeyAction::Release(key) => (*key, &[false]),
                KeyAction::Tap(key) => (*key, &[true, false]),
            };
            if let Some(key) = macos_keycode_to_evdev(key_code) {
                for down in phases {
                    self.fake_key_evdev(key.code(), *down);
                }
            }
        }
    }

    pub fn inject(&mut self, event: &WireInputEvent) -> io::Result<()> {
        if !event.x.is_finite()
            || !event.y.is_finite()
            || !event.scroll_dx.is_finite()
            || !event.scroll_dy.is_finite()
        {
            return Ok(());
        }
        if flushes_pending_text(event.event_type) {
            self.flush_pending_text();
        }
        if matches!(
            event.event_type,
            InputEventType::KeyDown
                | InputEventType::KeyUp
                | InputEventType::FlagsChanged
                | InputEventType::Reset
        ) {
            self.unicode_worker.wait_idle();
        }
        match event.event_type {
            InputEventType::MouseMove
            | InputEventType::LeftMouseDragged
            | InputEventType::RightMouseDragged
            | InputEventType::LeftMouseDown
            | InputEventType::LeftMouseUp
            | InputEventType::RightMouseDown
            | InputEventType::RightMouseUp
            | InputEventType::MiddleMouseDown
            | InputEventType::MiddleMouseUp
            | InputEventType::PenMove
            | InputEventType::PenDown
            | InputEventType::PenUp => {
                let (px, py) = map_normalized_to_output(event.x, event.y, self.geometry);
                let _xlib = xlib_lock();
                unsafe {
                    (self.xtest.fake_motion_event)(
                        self.display,
                        -1,
                        px as c_int,
                        py as c_int,
                        CURRENT_TIME,
                    );
                }
                let button = match event.event_type {
                    InputEventType::LeftMouseDown | InputEventType::PenDown => Some((1u32, 1)),
                    InputEventType::LeftMouseUp | InputEventType::PenUp => Some((1u32, 0)),
                    InputEventType::RightMouseDown => Some((3u32, 1)),
                    InputEventType::RightMouseUp => Some((3u32, 0)),
                    InputEventType::MiddleMouseDown => Some((2u32, 1)),
                    InputEventType::MiddleMouseUp => Some((2u32, 0)),
                    _ => None,
                };
                if let Some((btn, down)) = button {
                    unsafe {
                        (self.xtest.fake_button_event)(self.display, btn, down, CURRENT_TIME);
                    }
                }
            }
            InputEventType::ScrollWheel => {
                // Wire scroll is in browser pixels (positive dy scrolls content
                // down, as on uinput and Windows); X11 has only whole notches.
                let (dx, dy) = x11_wheel_notches_for_unit(
                    &mut self.wheel_remainder,
                    event.scroll_dx,
                    event.scroll_dy,
                    event.is_discrete_wheel(),
                );
                let steps_y = dy.abs().clamp(0, 10);
                let btn_y = if dy < 0 { 4u32 } else { 5u32 };
                for _ in 0..steps_y {
                    let _xlib = xlib_lock();
                    unsafe {
                        (self.xtest.fake_button_event)(self.display, btn_y, 1, CURRENT_TIME);
                        (self.xtest.fake_button_event)(self.display, btn_y, 0, CURRENT_TIME);
                    }
                }
                let steps_x = dx.abs().clamp(0, 10);
                let btn_x = if dx > 0 { 7u32 } else { 6u32 };
                for _ in 0..steps_x {
                    let _xlib = xlib_lock();
                    unsafe {
                        (self.xtest.fake_button_event)(self.display, btn_x, 1, CURRENT_TIME);
                        (self.xtest.fake_button_event)(self.display, btn_x, 0, CURRENT_TIME);
                    }
                }
            }
            InputEventType::KeyDown | InputEventType::KeyUp => {
                let is_down = event.event_type == InputEventType::KeyDown;
                if is_modifier_key(event.key_code) {
                    let actions = self.modifiers.key_changed(event.key_code, is_down);
                    self.apply_modifiers(&actions);
                } else if let Some(key) = macos_keycode_to_evdev(event.key_code) {
                    let actions = self.modifiers.sync(event.modifiers);
                    self.apply_modifiers(&actions);
                    self.fake_key_evdev(key.code(), is_down);
                    if is_down {
                        self.held_keys.insert(key.code());
                    } else {
                        self.held_keys.remove(&key.code());
                    }
                }
            }
            InputEventType::FlagsChanged => {
                let actions = self
                    .modifiers
                    .flags_changed(event.key_code, event.modifiers);
                self.apply_modifiers(&actions);
            }
            InputEventType::UnicodeChar => {
                if let Some(ch) = decode_utf16_unit(&mut self.pending_surrogate, event.key_code)? {
                    if ch != '\0' {
                        match text_input_route(ch) {
                            TextInputRoute::Evdev(key, shift) => {
                                self.flush_pending_text();
                                self.unicode_worker.wait_idle();
                                if shift {
                                    self.fake_key_evdev(42, true);
                                }
                                self.fake_key_evdev(key.code(), true);
                                self.fake_key_evdev(key.code(), false);
                                if shift {
                                    self.fake_key_evdev(42, false);
                                }
                            }
                            TextInputRoute::Unicode => {
                                if let Some(text) = self.unicode_batch.push(ch, Instant::now()) {
                                    self.unicode_worker.submit(text);
                                }
                            }
                        }
                    }
                }
            }
            InputEventType::Reset => {
                for btn in [1u32, 2, 3] {
                    let _xlib = xlib_lock();
                    unsafe {
                        (self.xtest.fake_button_event)(self.display, btn, 0, CURRENT_TIME);
                    }
                }
                let held: Vec<u16> = self.held_keys.drain().collect();
                for code in held {
                    self.fake_key_evdev(code, false);
                }
                let actions = self.modifiers.release_all();
                self.apply_modifiers(&actions);
                self.pending_surrogate = None;
                self.wheel_remainder = (0.0, 0.0);
            }
            InputEventType::RelativeMove
            | InputEventType::GamepadAxis
            | InputEventType::GamepadButtonDown
            | InputEventType::GamepadButtonUp => {}
        }
        {
            let _xlib = xlib_lock();
            unsafe {
                (self.x11.flush)(self.display);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod wheel_tests {
    use super::*;

    #[test]
    fn wheel_pixels_accumulate_into_signed_notches() {
        let mut remainder = (0.0, 0.0);
        // Positive dy scrolls content down: button 5 on X11.
        assert_eq!(x11_wheel_notches(&mut remainder, 0.0, 250.0), (0, 2));
        assert_eq!(x11_wheel_notches(&mut remainder, 0.0, 40.0), (0, 0));
        assert_eq!(x11_wheel_notches(&mut remainder, 0.0, 20.0), (0, 1));
        assert_eq!(x11_wheel_notches(&mut remainder, -120.0, -100.0), (-1, -1));
    }

    #[test]
    fn discrete_wheel_emits_at_least_one_notch_immediately() {
        let mut remainder = (0.0, 0.0);
        assert_eq!(
            x11_wheel_notches_for_unit(&mut remainder, 0.0, 10.0, true),
            (0, 1)
        );
        assert_eq!(
            x11_wheel_notches_for_unit(&mut remainder, -10.0, -10.0, true),
            (-1, -1)
        );
        // Pixel mode still requires accumulation to cross 100px.
        assert_eq!(
            x11_wheel_notches_for_unit(&mut remainder, 0.0, 10.0, false),
            (0, 0)
        );
    }
}

#[cfg(test)]
mod thread_tests {
    use super::*;

    #[test]
    fn loaded_libx11_has_its_thread_locks_enabled() {
        let Ok(x11) = X11Lib::load() else {
            return;
        };
        let global_lock = unsafe {
            x11._lib
                .get::<*mut *mut std::ffi::c_void>(b"_Xglobal_lock\0")
                .expect("libX11 exports _Xglobal_lock")
        };
        assert!(!unsafe { **global_lock }.is_null());
    }
}

#[cfg(test)]
mod managed_xvfb_tests {
    use super::*;
    use std::io::{BufRead, Write};

    struct Server(Child);

    impl Drop for Server {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    struct HeldNumber(u32);

    impl HeldNumber {
        /// Holds a number the way a server does before its socket exists: by the lock alone.
        fn claim(numbers: RangeInclusive<u32>) -> Self {
            for number in numbers {
                if display_socket_exists(number) {
                    continue;
                }
                let lock = std::fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(format!("/tmp/.X{number}-lock"));
                if let Ok(mut lock) = lock {
                    let held = Self(number);
                    writeln!(lock, "{:>10}", std::process::id()).expect("write the lock");
                    return held;
                }
            }
            panic!("no display number to hold");
        }
    }

    impl Drop for HeldNumber {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(format!("/tmp/.X{}-lock", self.0));
        }
    }

    fn xvfb_is_installed() -> bool {
        let installed = Command::new("Xvfb")
            .arg("-help")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok();
        if !installed {
            eprintln!("Xvfb is not installed; no managed server to test");
        }
        installed
    }

    fn number_of(display: &CStr) -> u32 {
        display.to_string_lossy()[1..].parse().expect("a number")
    }

    fn owner_of(number: u32) -> Pid {
        let pid = display_owner(number).expect("the server holds its lock");
        Pid::from_raw(pid.try_into().expect("a pid")).expect("a pid")
    }

    fn pidfd(pid: Pid) -> OwnedFd {
        pidfd_open(pid, PidfdFlags::empty()).expect("pidfd_open")
    }

    #[test]
    fn the_managed_server_outlives_a_session_and_ends_with_its_host() {
        if !xvfb_is_installed() {
            return;
        }
        static DISPLAY: ManagedDisplay = ManagedDisplay::new(300..=319);
        let lib = X11Lib::load().expect("libX11 ships with Xvfb");
        let host = DISPLAY.lease();
        let (display, session) = DISPLAY.ensure(lib).expect("a managed server");
        let number = number_of(&display);
        let server = pidfd(owner_of(number));

        drop(session);
        assert!(!exits_within(&server, 0));
        let (reconnected, session) = DISPLAY.ensure(lib).expect("the same server");
        assert_eq!(reconnected, display);

        drop(host);
        assert!(!exits_within(&server, 0));
        drop(session);
        assert!(exits_within(&server, 0));
        assert_eq!(display_owner(number), None);
    }

    /// Killing the process ends its threads the same way.
    #[test]
    fn the_managed_server_ends_when_its_owner_dies_without_stopping_it() {
        if !xvfb_is_installed() {
            return;
        }
        let lib = X11Lib::load().expect("libX11 ships with Xvfb");
        let (_, child) = std::thread::spawn(move || start_managed_xvfb(lib, 320..=339))
            .join()
            .expect("the owner thread")
            .expect("a managed server");
        let server = Server(child);
        assert!(exits_within(&pidfd(Pid::from_child(&server.0)), 10));
    }

    #[test]
    fn only_an_orphaned_server_of_ours_is_a_leftover() {
        if !xvfb_is_installed() {
            return;
        }
        let lib = X11Lib::load().expect("libX11 ships with Xvfb");
        let (display, child) = start_managed_xvfb(lib, 340..=359).expect("a managed server");
        let server = Server(child);
        let number = number_of(&display);
        let uid = rustix::process::getuid().as_raw();
        let facts = || ServerFacts::read(Pid::from_child(&server.0)).expect("facts");

        assert!(!facts().is_leftover(number, uid), "its daemon still runs");
        let orphan = || ServerFacts {
            orphaned: true,
            ..facts()
        };
        assert!(orphan().is_leftover(number, uid));
        assert!(!orphan().is_leftover(number, uid + 1));
        assert!(!orphan().is_leftover(number + 1, uid));
        let foreign = [
            ServerFacts {
                marked: false,
                ..orphan()
            },
            ServerFacts {
                stderr_is_null: false,
                ..orphan()
            },
            ServerFacts {
                cmdline: format!("Xvfb\0:{number}\0-ac\0").into_bytes(),
                ..orphan()
            },
        ];
        assert!(foreign.iter().all(|facts| !facts.is_leftover(number, uid)));
    }

    #[test]
    fn a_number_another_server_took_first_moves_the_managed_server_to_the_next() {
        if !xvfb_is_installed() {
            return;
        }
        let lib = X11Lib::load().expect("libX11 ships with Xvfb");
        // Clear of the numbers the sessions of parallel tests use.
        let held = HeldNumber::claim(200..=290);

        let (display, child) = start_managed_xvfb(lib, held.0..=299).expect("a later number");

        let server = Server(child);
        let number = number_of(&display);
        assert!(number > held.0);
        assert_eq!(display_owner(number), Some(server.0.id()));
        assert_eq!(display_owner(held.0), Some(std::process::id()));
    }

    /// Atoms live until the server resets, so one that survives a disconnect proves it did not.
    #[test]
    fn the_managed_server_does_not_reset_when_its_last_client_leaves() {
        let spawned = Command::new("Xvfb")
            .args(["-displayfd", "1"])
            .args(MANAGED_XVFB_ARGS)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn();
        let mut server = match spawned {
            Ok(child) => Server(child),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                eprintln!("Xvfb is not installed; no managed server to test");
                return;
            }
            Err(error) => panic!("failed to launch Xvfb: {error}"),
        };
        let stdout = server.0.stdout.take().expect("piped stdout");
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut line = String::new();
            let _ = std::io::BufReader::new(stdout).read_line(&mut line);
            let _ = ready_tx.send(line);
        });
        let number = ready_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("Xvfb reports its display number");
        let display = CString::new(format!(":{}", number.trim())).expect("display name");

        let lib = X11Lib::load().expect("libX11 ships with Xvfb");
        let client = unsafe { libloading::Library::new("libX11.so.6") }.expect("libX11");
        let intern_atom = unsafe {
            client.get::<unsafe extern "C" fn(DisplayPtr, *const c_char, c_int) -> c_ulong>(
                b"XInternAtom\0",
            )
        }
        .expect("XInternAtom");
        let name = c"FERRYX_RESET_PROBE";
        let intern = |only_if_exists: c_int| {
            let _xlib = xlib_lock();
            unsafe {
                let connection = (lib.open_display)(display.as_ptr());
                assert!(!connection.is_null(), "the server refused a connection");
                let atom = intern_atom(connection, name.as_ptr(), only_if_exists);
                (lib.close_display)(connection);
                atom
            }
        };
        assert_ne!(intern(0), 0);
        assert_ne!(intern(1), 0, "the server reset after its last client left");
    }
}
