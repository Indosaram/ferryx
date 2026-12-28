use std::collections::HashMap;
use std::sync::Arc;

/// Active remote-desktop keyboard shortcut capture target for a desktop window.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RdCaptureTarget {
    pub window_label: String,
    pub session_id: String,
    pub capture_shortcuts: bool,
    pub remap_cmd_to_ctrl: bool,
    pub fullscreen: bool,
}

/// Active native keyboard capture mode for a desktop window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RdCaptureMode {
    Off,
    Windowed,
    Fullscreen,
}

/// One page of an app window. A reload or a crash replaces the page while the window and its label
/// stay, so a session belongs to the page that opened it, not to the label.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RdPage {
    pub window_label: String,
    pub generation: u64,
}

impl RdPage {
    pub fn is_replaced_by(&self, page: &Self) -> bool {
        self.window_label == page.window_label && self.generation < page.generation
    }
}

type CaptureObserver = Arc<dyn Fn() + Send + Sync>;

/// Tauri-managed state coordinating native OS shortcut capture and clipboard flushing
/// with active remote desktop sessions.
#[derive(Clone, Default)]
pub struct RemoteDesktopState {
    captures: Arc<parking_lot::RwLock<HashMap<String, RdCaptureTarget>>>,
    focused_window: Arc<parking_lot::RwLock<Option<String>>>,
    /// The generation of each window's page. Labels stay after their window closes, so a window
    /// that reuses one never repeats a generation.
    pages: Arc<parking_lot::Mutex<HashMap<String, u64>>>,
    capture_observer: Arc<parking_lot::Mutex<Option<CaptureObserver>>>,
}

/// Stops the microphones, then ends the sessions, of the pages that `page` replaced.
pub fn end_pages_before(page: &RdPage) {
    crate::viewer_mic::SWITCHBOARD.close_pages_before(page);
    crate::commands::end_sessions_before(page);
}

impl RemoteDesktopState {
    /// Registers a platform callback invoked whenever any window's capture state or focus changes.
    pub fn set_capture_observer(&self, observer: CaptureObserver) {
        *self.capture_observer.lock() = Some(observer);
        self.notify_capture_changed();
    }

    fn notify_capture_changed(&self) {
        let observer = self.capture_observer.lock().clone();
        if let Some(observer) = observer {
            observer();
        }
    }

    pub fn set_capture(
        &self,
        window_label: String,
        session_id: Option<String>,
        capture_shortcuts: bool,
        remap_cmd_to_ctrl: bool,
        fullscreen: bool,
    ) {
        {
            let mut guard = self.captures.write();
            match session_id {
                Some(session_id) => {
                    if !capture_shortcuts && !fullscreen {
                        if guard
                            .get(&window_label)
                            .is_some_and(|target| target.session_id == session_id)
                        {
                            guard.remove(&window_label);
                        }
                    } else {
                        guard.insert(
                            window_label.clone(),
                            RdCaptureTarget {
                                window_label,
                                session_id,
                                capture_shortcuts: capture_shortcuts || fullscreen,
                                remap_cmd_to_ctrl,
                                fullscreen,
                            },
                        );
                    }
                }
                None => {
                    guard.remove(&window_label);
                }
            }
        }
        self.notify_capture_changed();
    }

    pub fn clear_session(&self, session_id: &str) {
        let removed = {
            let mut guard = self.captures.write();
            let before = guard.len();
            guard.retain(|_, target| target.session_id != session_id);
            guard.len() != before
        };
        if removed {
            self.notify_capture_changed();
        }
    }

    /// Records OS window focus transitions so fullscreen system-level hooks activate only while a
    /// Ferryx window with fullscreen RD capture owns focus.
    pub fn note_window_focus(&self, window_label: &str, focused: bool) {
        let changed = {
            let mut guard = self.focused_window.write();
            if focused {
                if guard.as_deref() == Some(window_label) {
                    false
                } else {
                    *guard = Some(window_label.to_owned());
                    true
                }
            } else if guard.as_deref() == Some(window_label) {
                *guard = None;
                true
            } else {
                false
            }
        };
        if changed {
            self.notify_capture_changed();
        }
    }

    /// The page a window shows now.
    pub fn page(&self, window_label: &str) -> RdPage {
        RdPage {
            window_label: window_label.to_owned(),
            generation: self.pages.lock().get(window_label).copied().unwrap_or(0),
        }
    }

    /// The window's page is gone: it was replaced, its process died, or the window closed. Its
    /// microphones stop and its sessions end; those of the window's next page are never touched,
    /// however late that happens.
    pub fn end_page(&self, window_label: &str) {
        *self
            .pages
            .lock()
            .entry(window_label.to_owned())
            .or_default() += 1;
        let next = self.page(window_label);
        // Closing can wait for a capture frame in progress, so it leaves the window event thread.
        std::thread::spawn(move || end_pages_before(&next));
        {
            self.captures.write().remove(window_label);
            let mut focused = self.focused_window.write();
            if focused.as_deref() == Some(window_label) {
                *focused = None;
            }
        }
        self.notify_capture_changed();
    }

    pub fn capture_mode_for_window(&self, window_label: &str) -> RdCaptureMode {
        let guard = self.captures.read();
        let Some(target) = guard.get(window_label) else {
            return RdCaptureMode::Off;
        };
        if !crate::commands::has_live_session(&target.session_id) {
            return RdCaptureMode::Off;
        }
        if target.fullscreen {
            RdCaptureMode::Fullscreen
        } else if target.capture_shortcuts {
            RdCaptureMode::Windowed
        } else {
            RdCaptureMode::Off
        }
    }

    pub fn is_window_capturing(&self, window_label: &str) -> bool {
        self.capture_mode_for_window(window_label) != RdCaptureMode::Off
    }

    pub fn is_window_capturing_fullscreen(&self, window_label: &str) -> bool {
        self.capture_mode_for_window(window_label) == RdCaptureMode::Fullscreen
    }

    /// Returns the label of the currently focused Ferryx window when it is capturing fullscreen RD.
    pub fn active_fullscreen_window_label(&self) -> Option<String> {
        let label = self.focused_window.read().clone()?;
        self.is_window_capturing_fullscreen(&label).then_some(label)
    }

    /// Reads current local clipboard text/image via `RdClipboardBridge` and immediately
    /// pushes any new local selection onto the session TCP stream before a paste chord.
    pub fn flush_local_clipboard_before_paste(&self, session_id: &str) {
        crate::commands::flush_local_clipboard_before_paste(session_id);
    }

    /// Forwards a captured native key event (in protocol/macOS virtual key code space) directly to
    /// the active remote desktop session for `window_label`. Returns `true` when dispatched.
    pub fn handle_captured_key(
        &self,
        window_label: &str,
        wire_key_code: u16,
        down: bool,
        modifiers_bits: u16,
    ) -> bool {
        let target = {
            let guard = self.captures.read();
            guard
                .get(window_label)
                .filter(|target| target.capture_shortcuts || target.fullscreen)
                .map(|target| (target.session_id.clone(), target.remap_cmd_to_ctrl))
        };
        let Some((session_id, remap_cmd_to_ctrl)) = target else {
            return false;
        };
        crate::commands::handle_macos_captured_key(
            &session_id,
            remap_cmd_to_ctrl,
            wire_key_code,
            down,
            modifiers_bits,
        )
    }

    /// Alias kept for macOS monitor callers; forwards via `handle_captured_key`.
    pub fn handle_macos_captured_key(
        &self,
        window_label: &str,
        mac_key_code: u16,
        down: bool,
        modifiers_bits: u16,
    ) -> bool {
        self.handle_captured_key(window_label, mac_key_code, down, modifiers_bits)
    }

    /// Releases previously captured keys using `release_modifiers_bits` (caller passes the modifier
    /// state BEFORE clearing the releasing modifier so `KeyUp` precedes `FlagsChanged`).
    pub fn release_captured_keys(
        &self,
        window_label: &str,
        key_codes: &[u16],
        release_modifiers_bits: u16,
    ) {
        for &code in key_codes {
            let _ = self.handle_captured_key(window_label, code, false, release_modifiers_bits);
        }
    }
}
