/// Active remote-desktop keyboard shortcut capture target for a desktop window.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RdCaptureTarget {
    pub window_label: String,
    pub session_id: String,
    pub capture_shortcuts: bool,
    pub remap_cmd_to_ctrl: bool,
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

/// Tauri-managed state coordinating native OS shortcut capture and clipboard flushing
/// with active remote desktop sessions.
#[derive(Clone, Default)]
pub struct RemoteDesktopState {
    active_capture: std::sync::Arc<parking_lot::RwLock<Option<RdCaptureTarget>>>,
    /// The generation of each window's page. Labels stay after their window closes, so a window
    /// that reuses one never repeats a generation.
    pages: std::sync::Arc<parking_lot::Mutex<std::collections::HashMap<String, u64>>>,
}

/// Stops the microphones, then ends the sessions, of the pages that `page` replaced.
pub fn end_pages_before(page: &RdPage) {
    crate::viewer_mic::SWITCHBOARD.close_pages_before(page);
    crate::commands::end_sessions_before(page);
}

impl RemoteDesktopState {
    pub fn set_capture(
        &self,
        window_label: String,
        session_id: Option<String>,
        capture_shortcuts: bool,
        remap_cmd_to_ctrl: bool,
    ) {
        let mut guard = self.active_capture.write();
        match session_id {
            Some(session_id) => {
                *guard = Some(RdCaptureTarget {
                    window_label,
                    session_id,
                    capture_shortcuts,
                    remap_cmd_to_ctrl,
                });
            }
            None => {
                if guard
                    .as_ref()
                    .is_some_and(|target| target.window_label == window_label)
                {
                    *guard = None;
                }
            }
        }
    }

    pub fn clear_session(&self, session_id: &str) {
        let mut guard = self.active_capture.write();
        if guard
            .as_ref()
            .is_some_and(|target| target.session_id == session_id)
        {
            *guard = None;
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
        let mut guard = self.active_capture.write();
        if guard
            .as_ref()
            .is_some_and(|target| target.window_label == window_label)
        {
            *guard = None;
        }
    }

    pub fn is_window_capturing(&self, window_label: &str) -> bool {
        let guard = self.active_capture.read();
        guard.as_ref().is_some_and(|target| {
            target.capture_shortcuts
                && target.window_label == window_label
                && crate::commands::has_live_session(&target.session_id)
        })
    }

    /// Reads current local clipboard text/image via `RdClipboardBridge` and immediately
    /// pushes any new local selection onto the session TCP stream before a paste chord.
    pub fn flush_local_clipboard_before_paste(&self, session_id: &str) {
        crate::commands::flush_local_clipboard_before_paste(session_id);
    }

    /// Forwards a captured native macOS key event directly to the active remote desktop
    /// session for `window_label`. Returns `true` when the key was handled and dispatched.
    pub fn handle_macos_captured_key(
        &self,
        window_label: &str,
        mac_key_code: u16,
        down: bool,
        modifiers_bits: u16,
    ) -> bool {
        let target = {
            let guard = self.active_capture.read();
            guard
                .as_ref()
                .filter(|target| target.capture_shortcuts && target.window_label == window_label)
                .map(|target| (target.session_id.clone(), target.remap_cmd_to_ctrl))
        };
        let Some((session_id, remap_cmd_to_ctrl)) = target else {
            return false;
        };
        crate::commands::handle_macos_captured_key(
            &session_id,
            remap_cmd_to_ctrl,
            mac_key_code,
            down,
            modifiers_bits,
        )
    }
}
