//! Linux GTK3 / GDK native keyboard capture for Remote Desktop.
//!
//! Connects `key-press-event` and `key-release-event` on every Ferryx app `GtkWindow` to capture
//! shortcuts and fullscreen special keys before WebKitGTK or app menus consume them, and performs
//! a best-effort `gdk::Seat` keyboard grab while a focused window is in fullscreen RD mode.

use std::cell::RefCell;
use std::collections::HashSet;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use gtk::gdk;
use gtk::glib;
use gtk::prelude::*;
use tauri::Manager;

use crate::ipc::remote_desktop::{RdCaptureMode, RemoteDesktopState};

use super::{
    evdev_keycode_to_wire, should_capture_linux_key, MOD_ALT, MOD_CAPS_LOCK, MOD_CTRL, MOD_META,
    MOD_SHIFT,
};

thread_local! {
    /// Window label currently holding a best-effort `gdk::Seat` fullscreen keyboard grab.
    static GRABBED_WINDOW: RefCell<Option<String>> = const { RefCell::new(None) };
}

fn gdk_modifiers_to_rd(state: gdk::ModifierType) -> u16 {
    let mut bits = 0u16;
    if state.contains(gdk::ModifierType::SHIFT_MASK) {
        bits |= MOD_SHIFT;
    }
    if state.contains(gdk::ModifierType::CONTROL_MASK) {
        bits |= MOD_CTRL;
    }
    if state.contains(gdk::ModifierType::MOD1_MASK) {
        bits |= MOD_ALT;
    }
    // Deliberately ignore META_MASK (X11 frequently aliases it to Alt/MOD1).
    if state.intersects(
        gdk::ModifierType::SUPER_MASK
            | gdk::ModifierType::HYPER_MASK
            | gdk::ModifierType::MOD4_MASK,
    ) {
        bits |= MOD_META;
    }
    if state.contains(gdk::ModifierType::LOCK_MASK) {
        bits |= MOD_CAPS_LOCK;
    }
    bits
}

fn ungrab_default_seat() {
    if let Some(seat) = gdk::Display::default().and_then(|display| display.default_seat()) {
        seat.ungrab();
    }
}

fn sync_fullscreen_grab<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    rd_state: &RemoteDesktopState,
) {
    let want = rd_state.active_fullscreen_window_label();
    GRABBED_WINDOW.with(|cell| {
        let mut current = cell.borrow_mut();
        if *current == want {
            return;
        }
        if current.take().is_some() {
            ungrab_default_seat();
        }
        let Some(label) = want else {
            return;
        };
        let Some(window) = app.get_webview_window(&label) else {
            return;
        };
        let Ok(gtk_window) = window.gtk_window() else {
            return;
        };
        let Some(gdk_window) = gtk_window.window() else {
            return;
        };
        let Some(seat) = gdk_window.display().default_seat() else {
            return;
        };
        let status = seat.grab(
            &gdk_window,
            gdk::SeatCapabilities::KEYBOARD,
            true,
            None::<&gdk::Cursor>,
            None::<&gdk::Event>,
            None,
        );
        if status == gdk::GrabStatus::Success {
            *current = Some(label);
            tracing::debug!("acquired GDK seat keyboard grab for fullscreen RD");
        } else {
            tracing::debug!(
                ?status,
                "GDK seat keyboard grab declined; continuing with GTK window capture"
            );
        }
    });
}

pub fn init<R: tauri::Runtime>(app: &tauri::AppHandle<R>, rd_state: &RemoteDesktopState) {
    let app_handle = app.clone();
    let rd = rd_state.clone();
    rd_state.set_capture_observer(std::sync::Arc::new(move || {
        let app_for_main = app_handle.clone();
        let rd_for_main = rd.clone();
        let _ = app_handle.run_on_main_thread(move || {
            sync_fullscreen_grab(&app_for_main, &rd_for_main);
        });
    }));
}

pub fn register_window<R: tauri::Runtime>(window: &tauri::WebviewWindow<R>) {
    let Some(rd_state) = window
        .try_state::<RemoteDesktopState>()
        .map(|state| state.inner().clone())
    else {
        return;
    };
    let Ok(gtk_window) = window.gtk_window() else {
        return;
    };

    let composing = Arc::new(AtomicBool::new(false));
    let composing_for_webview = Arc::clone(&composing);
    let _ = window.with_webview(move |platform_webview| {
        use webkit2gtk::{InputMethodContextExt, WebViewExt};
        if let Some(context) = platform_webview.inner().input_method_context() {
            let started = Arc::clone(&composing_for_webview);
            context.connect_preedit_started(move |_| started.store(true, Ordering::Relaxed));
            let finished = Arc::clone(&composing_for_webview);
            context.connect_preedit_finished(move |_| finished.store(false, Ordering::Relaxed));
        }
    });

    let captured_keys: Rc<RefCell<HashSet<u16>>> = Rc::new(RefCell::new(HashSet::new()));

    let press_label = window.label().to_owned();
    let press_rd = rd_state.clone();
    let press_keys = Rc::clone(&captured_keys);
    let press_composing = Arc::clone(&composing);
    gtk_window.connect_key_press_event(move |_, event| {
        let mode = press_rd.capture_mode_for_window(&press_label);
        if mode == RdCaptureMode::Off {
            let stuck: Vec<u16> = press_keys.borrow_mut().drain().collect();
            if !stuck.is_empty() {
                press_rd.release_captured_keys(&press_label, &stuck, 0);
            }
            return glib::Propagation::Proceed;
        }
        let evdev = event.hardware_keycode().saturating_sub(8);
        let Some(wire_key) = evdev_keycode_to_wire(evdev) else {
            return glib::Propagation::Proceed;
        };
        let mod_bits = gdk_modifiers_to_rd(event.state());
        if !should_capture_linux_key(
            mode,
            wire_key,
            mod_bits,
            press_composing.load(Ordering::Relaxed),
        ) {
            return glib::Propagation::Proceed;
        }
        if press_rd.handle_captured_key(&press_label, wire_key, true, mod_bits) {
            press_keys.borrow_mut().insert(wire_key);
            return glib::Propagation::Stop;
        }
        glib::Propagation::Proceed
    });

    let release_label = window.label().to_owned();
    let release_rd = rd_state.clone();
    let release_keys = Rc::clone(&captured_keys);
    gtk_window.connect_key_release_event(move |_, event| {
        let evdev = event.hardware_keycode().saturating_sub(8);
        let Some(wire_key) = evdev_keycode_to_wire(evdev) else {
            return glib::Propagation::Proceed;
        };
        if release_keys.borrow_mut().remove(&wire_key) {
            let mod_bits = gdk_modifiers_to_rd(event.state());
            let _ = release_rd.handle_captured_key(&release_label, wire_key, false, mod_bits);
            return glib::Propagation::Stop;
        }
        glib::Propagation::Proceed
    });

    let blur_label = window.label().to_owned();
    let blur_rd = rd_state;
    let blur_keys = captured_keys;
    gtk_window.connect_focus_out_event(move |_, _| {
        let stuck: Vec<u16> = blur_keys.borrow_mut().drain().collect();
        if !stuck.is_empty() {
            blur_rd.release_captured_keys(&blur_label, &stuck, 0);
        }
        glib::Propagation::Proceed
    });
}

pub fn unregister_window<R: tauri::Runtime>(window: &tauri::Window<R>) {
    let label = window.label().to_owned();
    let _ = window.run_on_main_thread(move || {
        GRABBED_WINDOW.with(|cell| {
            let mut current = cell.borrow_mut();
            if current.as_deref() == Some(label.as_str()) {
                *current = None;
                ungrab_default_seat();
            }
        });
    });
}
