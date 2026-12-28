//! Windows logoff and shutdown. A detached daemon has no console, and a process that loaded
//! user32 gets no logoff or shutdown console events, so they also arrive as window messages.

use crate::daemon::server::DaemonServer;
use std::sync::{Arc, Once, OnceLock};
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DispatchMessageW, GetMessageW, RegisterClassW, MSG,
    WM_ENDSESSION, WM_QUERYENDSESSION, WNDCLASSW,
};

/// Called with what ended the session; returns once the daemon has shut down.
pub type SessionEndHandler = Arc<dyn Fn(&'static str) + Send + Sync>;

static HANDLER: OnceLock<SessionEndHandler> = OnceLock::new();

/// Runs the graceful shutdown once; later and concurrent events wait for it. Must be called from
/// a thread outside the runtime.
pub fn shutdown_handler(
    server: Arc<DaemonServer>,
    runtime: tokio::runtime::Handle,
) -> SessionEndHandler {
    let once = Once::new();
    Arc::new(move |event| {
        once.call_once(|| runtime.block_on(server.shutdown_gracefully(event)));
    })
}

unsafe extern "system" fn window_proc(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match message {
        // Never a veto.
        WM_QUERYENDSESSION => 1,
        WM_ENDSESSION => {
            // FALSE means another application cancelled the end of the session.
            if wparam != 0 {
                if let Some(handler) = HANDLER.get() {
                    handler("session end");
                }
            }
            0
        }
        // SAFETY: the arguments are the ones Windows passed for this window.
        _ => unsafe { DefWindowProcW(window, message, wparam, lparam) },
    }
}

/// Creates the hidden top-level window on its own thread and returns its handle. Not a
/// message-only window: those get no broadcasts. One per process.
pub fn start_session_end_window(handler: SessionEndHandler) -> std::io::Result<isize> {
    if HANDLER.set(handler).is_err() {
        return Err(std::io::Error::other(
            "the session-end window already exists",
        ));
    }
    let (created, receiver) = std::sync::mpsc::channel();
    std::thread::Builder::new()
        .name("session-end".into())
        .spawn(move || {
            let class_name: Vec<u16> = "FerryxSessionEnd\0".encode_utf16().collect();
            // SAFETY: the class name and procedure outlive the window, every pointer passed is
            // valid or null as the API allows, and the message loop runs on the creating thread.
            unsafe {
                let instance = GetModuleHandleW(std::ptr::null());
                let mut class: WNDCLASSW = std::mem::zeroed();
                class.lpfnWndProc = Some(window_proc);
                class.hInstance = instance;
                class.lpszClassName = class_name.as_ptr();
                let window = if RegisterClassW(&class) == 0 {
                    std::ptr::null_mut()
                } else {
                    CreateWindowExW(
                        0,
                        class_name.as_ptr(),
                        class_name.as_ptr(),
                        0,
                        0,
                        0,
                        0,
                        0,
                        std::ptr::null_mut(),
                        std::ptr::null_mut(),
                        instance,
                        std::ptr::null(),
                    )
                };
                if window.is_null() {
                    let _ = created.send(Err(std::io::Error::last_os_error()));
                    return;
                }
                let _ = created.send(Ok(window as isize));
                let mut message: MSG = std::mem::zeroed();
                while GetMessageW(&mut message, std::ptr::null_mut(), 0, 0) > 0 {
                    DispatchMessageW(&message);
                }
            }
        })?;
    receiver.recv().map_err(std::io::Error::other)?
}
