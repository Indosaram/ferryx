//! macOS Remote Desktop fullscreen `CGEventTap` and AppKit IME helpers.
//!
//! The event tap is strictly guarded by `AXIsProcessTrusted()` (never created when untrusted),
//! installed lazily on the main thread's `CFRunLoop`, and enabled ONLY while a focused Ferryx
//! window has fullscreen RD capture active.

use std::cell::RefCell;
use std::collections::HashSet;
use std::ffi::c_void;
use std::ptr;

use crate::ipc::remote_desktop::RemoteDesktopState;

use super::{
    should_capture_macos_tap_key, KEY_ALT_LEFT, KEY_CTRL_LEFT, KEY_META_LEFT, KEY_SHIFT_LEFT,
    MOD_ALT, MOD_CAPS_LOCK, MOD_CTRL, MOD_META, MOD_SHIFT,
};

type CFMachPortRef = *mut c_void;
type CFRunLoopSourceRef = *mut c_void;
type CFRunLoopRef = *mut c_void;
type CFStringRef = *const c_void;
type CGEventTapProxy = *mut c_void;
type CGEventRef = *mut c_void;

type CGEventTapCallBack = unsafe extern "C" fn(
    proxy: CGEventTapProxy,
    event_type: u32,
    event: CGEventRef,
    user_info: *mut c_void,
) -> CGEventRef;

const K_CG_SESSION_EVENT_TAP: u32 = 1;
const K_CG_HEAD_INSERT_EVENT_TAP: u32 = 0;
const K_CG_EVENT_TAP_OPTION_DEFAULT: u32 = 0;

const K_CG_EVENT_KEY_DOWN: u32 = 10;
const K_CG_EVENT_KEY_UP: u32 = 11;
const K_CG_EVENT_FLAGS_CHANGED: u32 = 12;
const K_CG_EVENT_TAP_DISABLED_BY_TIMEOUT: u32 = 0xFFFF_FFFE;
const K_CG_EVENT_TAP_DISABLED_BY_USER_INPUT: u32 = 0xFFFF_FFFF;

const K_CG_KEYBOARD_EVENT_KEYCODE: u32 = 9;

const K_CG_EVENT_FLAG_MASK_ALPHA_SHIFT: u64 = 0x0001_0000;
const K_CG_EVENT_FLAG_MASK_SHIFT: u64 = 0x0002_0000;
const K_CG_EVENT_FLAG_MASK_CONTROL: u64 = 0x0004_0000;
const K_CG_EVENT_FLAG_MASK_ALTERNATE: u64 = 0x0008_0000;
const K_CG_EVENT_FLAG_MASK_COMMAND: u64 = 0x0010_0000;

#[link(name = "ApplicationServices", kind = "framework")]
extern "C" {
    fn AXIsProcessTrusted() -> bool;
}

#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    fn CGEventTapCreate(
        tap: u32,
        place: u32,
        options: u32,
        events_of_interest: u64,
        callback: CGEventTapCallBack,
        user_info: *mut c_void,
    ) -> CFMachPortRef;
    fn CGEventTapEnable(tap: CFMachPortRef, enable: bool);
    fn CGEventGetFlags(event: CGEventRef) -> u64;
    fn CGEventGetIntegerValueField(event: CGEventRef, field: u32) -> i64;
}

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    static kCFRunLoopCommonModes: CFStringRef;
    fn CFRunLoopGetMain() -> CFRunLoopRef;
    fn CFMachPortCreateRunLoopSource(
        allocator: *const c_void,
        port: CFMachPortRef,
        order: isize,
    ) -> CFRunLoopSourceRef;
    fn CFRunLoopAddSource(rl: CFRunLoopRef, source: CFRunLoopSourceRef, mode: CFStringRef);
    fn CFRelease(cf: *const c_void);
}

struct TapContext {
    rd_state: RemoteDesktopState,
}

#[derive(Default)]
struct MacosTapState {
    tap_port: CFMachPortRef,
    enabled: bool,
    logged_untrusted: bool,
    captured_keys: HashSet<u16>,
    prev_mods: u16,
    used_modifiers: u16,
    last_window_label: Option<String>,
}

thread_local! {
    /// Main-thread-only state for the process's fullscreen RD `CGEventTap`.
    static TAP_STATE: RefCell<MacosTapState> = RefCell::new(MacosTapState::default());
}

fn cg_flags_to_rd_modifiers(flags: u64) -> u16 {
    let mut bits = 0u16;
    if flags & K_CG_EVENT_FLAG_MASK_SHIFT != 0 {
        bits |= MOD_SHIFT;
    }
    if flags & K_CG_EVENT_FLAG_MASK_CONTROL != 0 {
        bits |= MOD_CTRL;
    }
    if flags & K_CG_EVENT_FLAG_MASK_ALTERNATE != 0 {
        bits |= MOD_ALT;
    }
    if flags & K_CG_EVENT_FLAG_MASK_COMMAND != 0 {
        bits |= MOD_META;
    }
    if flags & K_CG_EVENT_FLAG_MASK_ALPHA_SHIFT != 0 {
        bits |= MOD_CAPS_LOCK;
    }
    bits
}

fn release_tap_state(state: &mut MacosTapState, rd_state: &RemoteDesktopState) {
    let Some(label) = state.last_window_label.take() else {
        state.captured_keys.clear();
        state.used_modifiers = 0;
        state.prev_mods = 0;
        return;
    };
    let stuck: Vec<u16> = state.captured_keys.drain().collect();
    if !stuck.is_empty() {
        rd_state.release_captured_keys(&label, &stuck, state.prev_mods);
    }
    let used = state.used_modifiers;
    state.used_modifiers = 0;
    state.prev_mods = 0;
    for (bit, key) in [
        (MOD_META, KEY_META_LEFT),
        (MOD_CTRL, KEY_CTRL_LEFT),
        (MOD_ALT, KEY_ALT_LEFT),
        (MOD_SHIFT, KEY_SHIFT_LEFT),
    ] {
        if used & bit != 0 {
            let _ = rd_state.handle_captured_key(&label, key, false, 0);
        }
    }
}

unsafe extern "C" fn tap_callback(
    _proxy: CGEventTapProxy,
    event_type: u32,
    event: CGEventRef,
    user_info: *mut c_void,
) -> CGEventRef {
    let result = std::panic::catch_unwind(|| {
        if user_info.is_null() {
            return event;
        }
        // SAFETY: `user_info` is the leaked `Box<TapContext>` registered with this tap for app lifetime.
        let ctx = unsafe { &*(user_info as *const TapContext) };

        if event_type == K_CG_EVENT_TAP_DISABLED_BY_TIMEOUT
            || event_type == K_CG_EVENT_TAP_DISABLED_BY_USER_INPUT
        {
            let want_active = ctx.rd_state.active_fullscreen_window_label().is_some();
            TAP_STATE.with(|cell| {
                let mut state = cell.borrow_mut();
                if !state.tap_port.is_null() {
                    // SAFETY: `tap_port` was created on this main thread and stays live for app lifetime.
                    unsafe { CGEventTapEnable(state.tap_port, want_active) };
                    state.enabled = want_active;
                }
            });
            return event;
        }

        let Some(label) = ctx.rd_state.active_fullscreen_window_label() else {
            return event;
        };

        // SAFETY: `event` is a valid CoreGraphics event supplied by the tap callback.
        let key_code =
            unsafe { CGEventGetIntegerValueField(event, K_CG_KEYBOARD_EVENT_KEYCODE) } as u16;
        let mod_bits = cg_flags_to_rd_modifiers(unsafe { CGEventGetFlags(event) });

        match event_type {
            K_CG_EVENT_FLAGS_CHANGED => {
                TAP_STATE.with(|cell| {
                    let mut state = cell.borrow_mut();
                    let prev_mods = state.prev_mods;
                    state.prev_mods = mod_bits;
                    let released_mask =
                        (prev_mods & !mod_bits) & (MOD_META | MOD_CTRL | MOD_ALT | MOD_SHIFT);
                    if released_mask != 0 {
                        let stuck: Vec<u16> = state.captured_keys.drain().collect();
                        if !stuck.is_empty() {
                            ctx.rd_state
                                .release_captured_keys(&label, &stuck, prev_mods);
                        }
                        for (bit, key) in [
                            (MOD_META, KEY_META_LEFT),
                            (MOD_CTRL, KEY_CTRL_LEFT),
                            (MOD_ALT, KEY_ALT_LEFT),
                            (MOD_SHIFT, KEY_SHIFT_LEFT),
                        ] {
                            if (released_mask & bit != 0) && (state.used_modifiers & bit != 0) {
                                state.used_modifiers &= !bit;
                                let _ = ctx
                                    .rd_state
                                    .handle_captured_key(&label, key, false, mod_bits);
                            }
                        }
                    }
                });
                event
            }
            K_CG_EVENT_KEY_UP => {
                let swallowed = TAP_STATE.with(|cell| {
                    let mut state = cell.borrow_mut();
                    if state.captured_keys.remove(&key_code) {
                        let _ = ctx
                            .rd_state
                            .handle_captured_key(&label, key_code, false, mod_bits);
                        true
                    } else {
                        false
                    }
                });
                if swallowed {
                    ptr::null_mut()
                } else {
                    event
                }
            }
            K_CG_EVENT_KEY_DOWN => {
                if !should_capture_macos_tap_key(key_code, mod_bits) {
                    return event;
                }
                if ctx
                    .rd_state
                    .handle_captured_key(&label, key_code, true, mod_bits)
                {
                    TAP_STATE.with(|cell| {
                        let mut state = cell.borrow_mut();
                        state.prev_mods = mod_bits;
                        state.last_window_label = Some(label);
                        state.captured_keys.insert(key_code);
                        state.used_modifiers |=
                            mod_bits & (MOD_META | MOD_CTRL | MOD_ALT | MOD_SHIFT);
                    });
                    return ptr::null_mut();
                }
                event
            }
            _ => event,
        }
    });
    result.unwrap_or(event)
}

fn sync_event_tap_on_main_thread(rd_state: &RemoteDesktopState) {
    let want_active = rd_state.active_fullscreen_window_label().is_some();
    TAP_STATE.with(|cell| {
        let mut state = cell.borrow_mut();
        if !want_active {
            if !state.tap_port.is_null() && state.enabled {
                // SAFETY: tap_port was created on the main thread and stays live for app lifetime.
                unsafe { CGEventTapEnable(state.tap_port, false) };
                state.enabled = false;
            }
            release_tap_state(&mut state, rd_state);
            return;
        }

        if state.tap_port.is_null() {
            // SAFETY: pure Accessibility trust query with no side effects.
            let trusted = unsafe { AXIsProcessTrusted() };
            if !trusted {
                if !state.logged_untrusted {
                    state.logged_untrusted = true;
                    tracing::info!(
                        "macOS Accessibility permission not granted; fullscreen RD CGEventTap disabled (local NSEvent capture remains active)"
                    );
                }
                return;
            }
            state.logged_untrusted = false;
            let mask = (1u64 << K_CG_EVENT_KEY_DOWN)
                | (1u64 << K_CG_EVENT_KEY_UP)
                | (1u64 << K_CG_EVENT_FLAGS_CHANGED);
            let ctx = Box::into_raw(Box::new(TapContext {
                rd_state: rd_state.clone(),
            }));
            // SAFETY: runs on main thread; callback and run loop source remain registered on the
            // main run loop while `tap_port` lives for the app lifetime.
            let tap_port = unsafe {
                CGEventTapCreate(
                    K_CG_SESSION_EVENT_TAP,
                    K_CG_HEAD_INSERT_EVENT_TAP,
                    K_CG_EVENT_TAP_OPTION_DEFAULT,
                    mask,
                    tap_callback,
                    ctx as *mut c_void,
                )
            };
            if tap_port.is_null() {
                unsafe { drop(Box::from_raw(ctx)) };
                tracing::warn!("failed to create macOS CGEventTap for fullscreen RD capture");
                return;
            }
            unsafe {
                let source = CFMachPortCreateRunLoopSource(ptr::null(), tap_port, 0);
                if source.is_null() {
                    CFRelease(tap_port);
                    drop(Box::from_raw(ctx));
                    tracing::warn!("failed to create CFRunLoopSource for fullscreen RD CGEventTap");
                    return;
                }
                CFRunLoopAddSource(CFRunLoopGetMain(), source, kCFRunLoopCommonModes);
                CFRelease(source);
                CGEventTapEnable(tap_port, true);
            }
            state.tap_port = tap_port;
            state.enabled = true;
            tracing::debug!("enabled macOS CGEventTap for fullscreen RD capture");
            return;
        }

        if !state.enabled {
            // SAFETY: tap_port is valid and main-thread owned.
            unsafe { CGEventTapEnable(state.tap_port, true) };
            state.enabled = true;
        }
    });
}

/// Wires the fullscreen RD `CGEventTap` observer onto `rd_state`.
pub fn init<R: tauri::Runtime>(app: &tauri::AppHandle<R>, rd_state: &RemoteDesktopState) {
    let app_handle = app.clone();
    let state_for_observer = rd_state.clone();
    rd_state.set_capture_observer(std::sync::Arc::new(move || {
        let rd = state_for_observer.clone();
        let _ = app_handle.run_on_main_thread(move || {
            sync_event_tap_on_main_thread(&rd);
        });
    }));
}

/// Clears any underlined IME preedit text on the window's first responder after intercepting a
/// command/control/option shortcut so marked text does not linger behind the hidden proxy input.
pub fn unmark_first_responder_text(event: &objc2_app_kit::NSEvent) {
    let Some(mtm) = objc2::MainThreadMarker::new() else {
        return;
    };
    let Some(responder) = event.window(mtm).and_then(|window| window.firstResponder()) else {
        return;
    };
    let responder: &objc2::runtime::AnyObject = &responder;
    if !responder.class().responds_to(objc2::sel!(unmarkText)) {
        return;
    }
    // SAFETY: selector verified via responds_to; NSTextInputClient declares `- (void)unmarkText`.
    unsafe {
        let _: () = objc2::msg_send![responder, unmarkText];
    }
}
