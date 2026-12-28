//! Windows `WH_KEYBOARD_LL` native keyboard capture for Remote Desktop.
//!
//! Installed lazily on the GUI main thread only while at least one Ferryx app window has active
//! RD shortcut capture (`Windowed` or `Fullscreen`), and unhooked immediately when no window is
//! capturing. Intercepts keys strictly when the foreground root HWND belongs to a registered
//! Ferryx window and ignores injected events (`LLKHF_INJECTED`) to prevent feedback loops.

use std::collections::{HashMap, HashSet};
use std::ffi::c_void;
use std::sync::Mutex;

use raw_window_handle::{HasWindowHandle, RawWindowHandle};

use crate::ipc::remote_desktop::{RdCaptureMode, RemoteDesktopState};

use super::{
    should_capture_windows_key, windows_vk_to_wire, KEY_META_LEFT, KEY_META_RIGHT, MOD_ALT,
    MOD_CAPS_LOCK, MOD_CTRL, MOD_META, MOD_SHIFT,
};

type Hwnd = *mut c_void;
type Hinstance = *mut c_void;
type Hhook = *mut c_void;

const WH_KEYBOARD_LL: i32 = 13;
const HC_ACTION: i32 = 0;
const GA_ROOT: u32 = 2;

const WM_KEYDOWN: usize = 0x0100;
const WM_KEYUP: usize = 0x0101;
const WM_SYSKEYDOWN: usize = 0x0104;
const WM_SYSKEYUP: usize = 0x0105;

const LLKHF_EXTENDED: u32 = 0x01;
const LLKHF_LOWER_IL_INJECTED: u32 = 0x02;
const LLKHF_INJECTED: u32 = 0x10;

#[repr(C)]
struct KbdllHookStruct {
    vk_code: u32,
    scan_code: u32,
    flags: u32,
    time: u32,
    dw_extra_info: usize,
}

#[link(name = "user32")]
unsafe extern "system" {
    fn SetWindowsHookExW(
        id_hook: i32,
        lpfn: Option<unsafe extern "system" fn(i32, usize, isize) -> isize>,
        hmod: Hinstance,
        dw_thread_id: u32,
    ) -> Hhook;
    fn CallNextHookEx(hhk: Hhook, n_code: i32, wparam: usize, lparam: isize) -> isize;
    fn UnhookWindowsHookEx(hhk: Hhook) -> i32;
    fn GetForegroundWindow() -> Hwnd;
    fn GetAncestor(hwnd: Hwnd, ga_flags: u32) -> Hwnd;
    fn GetAsyncKeyState(vkey: i32) -> i16;
    fn GetKeyState(vkey: i32) -> i16;
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetModuleHandleW(name: *const u16) -> Hinstance;
}

#[derive(Default)]
struct WinCaptureRuntime {
    rd_state: Option<RemoteDesktopState>,
    /// Registered app windows keyed by root HWND (`isize`) -> window label.
    windows: HashMap<isize, String>,
    /// Hook handle (`isize`) when installed on the main thread.
    hook: Option<isize>,
    /// Wire key codes currently pressed and swallowed by this hook, keyed by window label.
    captured_keys: HashMap<String, HashSet<u16>>,
    /// Tracks swallowed `VK_LWIN`/`VK_RWIN` in fullscreen so `Win+*` chords still see `MOD_META`
    /// even though Windows never observes the swallowed keydown in `GetAsyncKeyState`.
    swallowed_lwin: bool,
    swallowed_rwin: bool,
}

static RUNTIME: Mutex<Option<WinCaptureRuntime>> = Mutex::new(None);

fn key_is_down(vk: i32) -> bool {
    // SAFETY: Win32 keyboard state query.
    unsafe { (GetAsyncKeyState(vk) as u16 & 0x8000) != 0 }
}

fn current_modifier_bits(
    transition_vk: u16,
    down: bool,
    swallowed_lwin: bool,
    swallowed_rwin: bool,
) -> u16 {
    let shift_down = match transition_vk {
        0xA0 => down || key_is_down(0xA1),
        0xA1 => down || key_is_down(0xA0),
        0x10 => down,
        _ => key_is_down(0xA0) || key_is_down(0xA1),
    };
    let ctrl_down = match transition_vk {
        0xA2 => down || key_is_down(0xA3),
        0xA3 => down || key_is_down(0xA2),
        0x11 => down,
        _ => key_is_down(0xA2) || key_is_down(0xA3),
    };
    let alt_down = match transition_vk {
        0xA4 => down || key_is_down(0xA5),
        0xA5 => down || key_is_down(0xA4),
        0x12 => down,
        _ => key_is_down(0xA4) || key_is_down(0xA5),
    };
    let meta_down = match transition_vk {
        0x5B => down || key_is_down(0x5C) || swallowed_rwin,
        0x5C => down || key_is_down(0x5B) || swallowed_lwin,
        _ => key_is_down(0x5B) || key_is_down(0x5C) || swallowed_lwin || swallowed_rwin,
    };

    let mut bits = 0u16;
    if shift_down {
        bits |= MOD_SHIFT;
    }
    if ctrl_down {
        bits |= MOD_CTRL;
    }
    if alt_down {
        bits |= MOD_ALT;
    }
    if meta_down {
        bits |= MOD_META;
    }
    // SAFETY: Win32 toggle state query for VK_CAPITAL.
    if unsafe { (GetKeyState(0x14) & 1) != 0 } {
        bits |= MOD_CAPS_LOCK;
    }
    bits
}

fn release_pending(rd_state: Option<RemoteDesktopState>, pending: Vec<(String, Vec<u16>)>) {
    let Some(rd_state) = rd_state else {
        return;
    };
    for (label, keys) in pending {
        if !keys.is_empty() {
            rd_state.release_captured_keys(&label, &keys, 0);
        }
    }
}

fn drain_all_captured(
    rt: &mut WinCaptureRuntime,
) -> (Option<RemoteDesktopState>, Vec<(String, Vec<u16>)>) {
    rt.swallowed_lwin = false;
    rt.swallowed_rwin = false;
    let pending = rt
        .captured_keys
        .drain()
        .map(|(label, keys)| (label, keys.into_iter().collect()))
        .collect();
    (rt.rd_state.clone(), pending)
}

fn drain_window_captured(rt: &mut WinCaptureRuntime, label: &str) -> Vec<u16> {
    let mut keys: Vec<u16> = rt
        .captured_keys
        .remove(label)
        .map(|set| set.into_iter().collect())
        .unwrap_or_default();
    if keys.contains(&KEY_META_LEFT) {
        rt.swallowed_lwin = false;
    }
    if keys.contains(&KEY_META_RIGHT) {
        rt.swallowed_rwin = false;
    }
    // Ensure non-modifier keys release before modifier keys when draining on focus/mode loss.
    keys.sort_by_key(|k| usize::from(*k == KEY_META_LEFT || *k == KEY_META_RIGHT));
    keys
}

fn root_hwnd_of<W: HasWindowHandle>(window: &W) -> Option<isize> {
    let handle = window.window_handle().ok()?;
    match handle.as_raw() {
        RawWindowHandle::Win32(win32) => {
            let raw = win32.hwnd.get() as Hwnd;
            // SAFETY: Win32 HWND from a live Tauri window.
            let root = unsafe { GetAncestor(raw, GA_ROOT) };
            Some(if root.is_null() {
                raw as isize
            } else {
                root as isize
            })
        }
        _ => None,
    }
}

unsafe extern "system" fn keyboard_ll_hook_proc(
    n_code: i32,
    wparam: usize,
    lparam: isize,
) -> isize {
    let outcome = std::panic::catch_unwind(|| {
        if n_code < HC_ACTION || lparam == 0 {
            return None;
        }
        let down = match wparam {
            WM_KEYDOWN | WM_SYSKEYDOWN => true,
            WM_KEYUP | WM_SYSKEYUP => false,
            _ => return None,
        };
        // SAFETY: `lparam` points to a valid `KbdllHookStruct` when `n_code >= HC_ACTION`.
        let kb = unsafe { &*(lparam as *const KbdllHookStruct) };
        if kb.flags & (LLKHF_INJECTED | LLKHF_LOWER_IL_INJECTED) != 0 {
            return None;
        }

        // SAFETY: Win32 foreground window queries on the hook thread.
        let fg = unsafe { GetForegroundWindow() };
        let lookup_hwnd = if fg.is_null() {
            None
        } else {
            let root_fg = unsafe { GetAncestor(fg, GA_ROOT) };
            Some(if root_fg.is_null() {
                fg as isize
            } else {
                root_fg as isize
            })
        };

        let (rd_state, label, swallowed_lwin, swallowed_rwin) = {
            let mut guard = RUNTIME.lock().ok()?;
            let rt = guard.as_mut()?;
            let label = lookup_hwnd.and_then(|hwnd| rt.windows.get(&hwnd).cloned());
            let Some(label) = label else {
                // Focus moved outside Ferryx: release any keys this hook swallowed so nothing sticks.
                let pending =
                    if !rt.captured_keys.is_empty() || rt.swallowed_lwin || rt.swallowed_rwin {
                        Some(drain_all_captured(rt))
                    } else {
                        None
                    };
                drop(guard);
                if let Some((rd, keys)) = pending {
                    release_pending(rd, keys);
                }
                return None;
            };
            let rd_state = rt.rd_state.clone()?;
            (rd_state, label, rt.swallowed_lwin, rt.swallowed_rwin)
        };

        let mode = rd_state.capture_mode_for_window(&label);
        if mode == RdCaptureMode::Off {
            let stuck = RUNTIME
                .lock()
                .ok()
                .and_then(|mut guard| guard.as_mut().map(|rt| drain_window_captured(rt, &label)))
                .unwrap_or_default();
            if !stuck.is_empty() {
                rd_state.release_captured_keys(&label, &stuck, 0);
            }
            return None;
        }

        let vk = kb.vk_code as u16;
        let extended = (kb.flags & LLKHF_EXTENDED) != 0;
        let wire_key = windows_vk_to_wire(vk, extended)?;
        let mod_bits = current_modifier_bits(vk, down, swallowed_lwin, swallowed_rwin);

        if !down {
            let was_captured = RUNTIME
                .lock()
                .ok()
                .and_then(|mut guard| {
                    let rt = guard.as_mut()?;
                    if vk == 0x5B {
                        rt.swallowed_lwin = false;
                    } else if vk == 0x5C {
                        rt.swallowed_rwin = false;
                    }
                    rt.captured_keys
                        .get_mut(&label)
                        .map(|keys| keys.remove(&wire_key))
                })
                .unwrap_or(false);
            if was_captured {
                let _ = rd_state.handle_captured_key(&label, wire_key, false, mod_bits);
                return Some(1isize);
            }
            return None;
        }

        if !should_capture_windows_key(mode, vk, extended, mod_bits) {
            return None;
        }
        if rd_state.handle_captured_key(&label, wire_key, true, mod_bits) {
            if let Ok(mut guard) = RUNTIME.lock() {
                if let Some(rt) = guard.as_mut() {
                    if vk == 0x5B {
                        rt.swallowed_lwin = true;
                    } else if vk == 0x5C {
                        rt.swallowed_rwin = true;
                    }
                    rt.captured_keys.entry(label).or_default().insert(wire_key);
                }
            }
            return Some(1isize);
        }
        None
    });

    if let Ok(Some(swallowed)) = outcome {
        return swallowed;
    }
    // SAFETY: forwards unhandled hook event to the next hook in the chain.
    unsafe { CallNextHookEx(std::ptr::null_mut(), n_code, wparam, lparam) }
}

fn sync_hook_on_main_thread() {
    let pending_release = {
        let Ok(mut guard) = RUNTIME.lock() else {
            return;
        };
        let Some(rt) = guard.as_mut() else {
            return;
        };
        let any_capturing = rt.rd_state.as_ref().is_some_and(|rd_state| {
            rt.windows
                .values()
                .any(|label| rd_state.is_window_capturing(label))
        });

        if any_capturing && rt.hook.is_none() {
            // SAFETY: runs on GUI main thread which pumps Win32 messages; hook proc is static.
            let hook = unsafe {
                let module = GetModuleHandleW(std::ptr::null());
                SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard_ll_hook_proc), module, 0)
            };
            if !hook.is_null() {
                rt.hook = Some(hook as isize);
                tracing::debug!("installed Windows WH_KEYBOARD_LL hook for RD capture");
            } else {
                tracing::warn!("failed to install Windows WH_KEYBOARD_LL hook for RD capture");
            }
            None
        } else if !any_capturing {
            if let Some(hook) = rt.hook.take() {
                // SAFETY: hook handle was installed on this same main thread.
                unsafe {
                    let _ = UnhookWindowsHookEx(hook as Hhook);
                }
                tracing::debug!("unhooked Windows WH_KEYBOARD_LL hook for RD capture");
                Some(drain_all_captured(rt))
            } else {
                None
            }
        } else {
            None
        }
    };
    if let Some((rd, keys)) = pending_release {
        release_pending(rd, keys);
    }
}

pub fn init<R: tauri::Runtime>(app: &tauri::AppHandle<R>, rd_state: &RemoteDesktopState) {
    if let Ok(mut guard) = RUNTIME.lock() {
        let rt = guard.get_or_insert_with(WinCaptureRuntime::default);
        rt.rd_state = Some(rd_state.clone());
    }
    let app_handle = app.clone();
    rd_state.set_capture_observer(std::sync::Arc::new(move || {
        let _ = app_handle.run_on_main_thread(sync_hook_on_main_thread);
    }));
}

pub fn register_window<R: tauri::Runtime>(window: &tauri::WebviewWindow<R>) {
    let Some(hwnd) = root_hwnd_of(&window.as_ref().window()) else {
        return;
    };
    if let Ok(mut guard) = RUNTIME.lock() {
        let rt = guard.get_or_insert_with(WinCaptureRuntime::default);
        rt.windows.insert(hwnd, window.label().to_owned());
    }
    let _ = window.run_on_main_thread(sync_hook_on_main_thread);
}

pub fn unregister_window<R: tauri::Runtime>(window: &tauri::Window<R>) {
    let label = window.label().to_owned();
    let pending = RUNTIME.lock().ok().and_then(|mut guard| {
        let rt = guard.as_mut()?;
        rt.windows.retain(|_, v| v != &label);
        let keys = drain_window_captured(rt, &label);
        Some((rt.rd_state.clone(), vec![(label, keys)]))
    });
    if let Some((rd, keys)) = pending {
        release_pending(rd, keys);
    }
    let _ = window.run_on_main_thread(sync_hook_on_main_thread);
}
