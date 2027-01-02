//! Downloads, find in page, zoom, print, file chooser and the page Notification shim.
//!
//! Every decision (where a download goes, which file the page gets, whether a site may
//! notify) is Ferryx's: the engine reports with an event and waits for the answering command.
//! All handlers here run on the CEF UI thread, like the commands, so the pending callbacks live
//! in thread-locals.

use super::{Key, browser_of, emit, key_of};
use cef::*;
use ferryx_browser_engine_protocol::{
    DownloadAction, DownloadFailure, DownloadState, Event, FileDialogMode as PaneFileDialogMode,
    PAGE_MESSAGE_CONSOLE_PREFIX, PagePermission, PrintPdfOptions, notification_permission_script,
    notification_shim,
};
use std::cell::{Cell, RefCell};
use std::collections::HashMap;

/// Report progress at most this often in bytes, besides every state change.
const PROGRESS_STEP_BYTES: u64 = 512 * 1024;

struct Download {
    /// Answered by [`Command::DownloadPath`](ferryx_browser_engine_protocol::Command).
    before: Option<BeforeDownloadCallback>,
    /// The latest control handle CEF gave for the download.
    control: Option<DownloadItemCallback>,
    last_state: Option<DownloadState>,
    last_reported: u64,
    /// Ferryx answered with an empty path: the download is cancelled once CEF hands a control.
    refused: bool,
}

thread_local! {
    static DOWNLOADS: RefCell<HashMap<u32, Download>> = RefCell::new(HashMap::new());
    static FILE_DIALOGS: RefCell<HashMap<u32, FileDialogCallback>> = RefCell::new(HashMap::new());
    static NEXT_DIALOG: Cell<u32> = const { Cell::new(1) };
    /// Tab to the nonce its current main-frame shim logs after the prefix; console lines without
    /// it (another frame, an older document) are not the shim's.
    static SHIM_NONCES: RefCell<HashMap<String, String>> = RefCell::new(HashMap::new());
}

fn tab_of(browser: Option<&mut Browser>) -> String {
    match browser.and_then(key_of) {
        Some(Key::Tab(tab)) => tab,
        _ => String::new(),
    }
}

fn host_of(tab: &str) -> Option<BrowserHost> {
    browser_of(tab).and_then(|browser| browser.host())
}

fn text(value: Option<&CefString>) -> String {
    value.map(CefString::to_string).unwrap_or_default()
}

fn user_text(value: CefStringUserfree) -> String {
    CefString::from(&value).to_string()
}

fn list(value: Option<&mut CefStringList>) -> Vec<String> {
    let Some(value) = value else {
        return Vec::new();
    };
    let raw: *mut sys::_cef_string_list_t = value.into();
    // A borrowed view: dropping it does not free CEF's list.
    CefStringList::from(raw).into_iter().collect()
}

fn bytes(value: i64) -> Option<u64> {
    u64::try_from(value).ok()
}

fn failure(reason: DownloadInterruptReason) -> DownloadFailure {
    if reason == DownloadInterruptReason::FILE_NO_SPACE {
        DownloadFailure::DiskFull
    } else if reason == DownloadInterruptReason::FILE_ACCESS_DENIED
        || reason == DownloadInterruptReason::FILE_BLOCKED
    {
        DownloadFailure::AccessDenied
    } else if [
        DownloadInterruptReason::NETWORK_FAILED,
        DownloadInterruptReason::NETWORK_TIMEOUT,
        DownloadInterruptReason::NETWORK_DISCONNECTED,
        DownloadInterruptReason::NETWORK_SERVER_DOWN,
    ]
    .contains(&reason)
    {
        DownloadFailure::Network
    } else if [
        DownloadInterruptReason::SERVER_FAILED,
        DownloadInterruptReason::SERVER_BAD_CONTENT,
        DownloadInterruptReason::SERVER_UNAUTHORIZED,
        DownloadInterruptReason::SERVER_FORBIDDEN,
        DownloadInterruptReason::SERVER_UNREACHABLE,
    ]
    .contains(&reason)
    {
        DownloadFailure::Server
    } else {
        DownloadFailure::Other
    }
}

fn state_of(item: &DownloadItem) -> DownloadState {
    if item.is_complete() != 0 {
        DownloadState::Complete
    } else if item.is_canceled() != 0 {
        DownloadState::Cancelled
    } else if item.is_interrupted() != 0 {
        DownloadState::Failed(failure(item.interrupt_reason()))
    } else if item.is_paused() != 0 {
        DownloadState::Paused
    } else {
        DownloadState::InProgress
    }
}

fn finished(state: DownloadState) -> bool {
    matches!(
        state,
        DownloadState::Complete | DownloadState::Cancelled | DownloadState::Failed(_)
    )
}

/// Answers [`Event::DownloadBegin`]: an empty path cancels the download. CEF cancels a
/// download whose before-download callback is released without being run.
pub(super) fn download_path(download: u32, path: &str) {
    let before = DOWNLOADS.with_borrow_mut(|downloads| {
        let entry = downloads.get_mut(&download)?;
        if path.is_empty() {
            entry.refused = true;
            if let Some(control) = entry.control.as_ref() {
                control.cancel();
            }
        }
        entry.before.take()
    });
    if path.is_empty() {
        // The entry stays (marked refused) so a late update is cancelled too.
        drop(before);
        return;
    }
    if let Some(before) = before {
        before.cont(Some(&CefString::from(path)), 0);
    }
}

pub(super) fn download_control(download: u32, action: DownloadAction) {
    DOWNLOADS.with_borrow(|downloads| {
        let Some(control) = downloads
            .get(&download)
            .and_then(|entry| entry.control.as_ref())
        else {
            return;
        };
        match action {
            DownloadAction::Cancel => control.cancel(),
            DownloadAction::Pause => control.pause(),
            DownloadAction::Resume => control.resume(),
        }
    });
}

pub(super) fn file_chosen(request: u32, paths: &[String]) {
    let Some(callback) = FILE_DIALOGS.with_borrow_mut(|dialogs| dialogs.remove(&request)) else {
        return;
    };
    if paths.is_empty() {
        callback.cancel();
        return;
    }
    let mut chosen = CefStringList::new();
    for path in paths {
        chosen.append(path);
    }
    callback.cont(Some(&mut chosen));
}

pub(super) fn find(tab: &str, query: &str, forward: bool, match_case: bool, find_next: bool) {
    if let Some(host) = host_of(tab) {
        host.find(
            Some(&CefString::from(query)),
            forward as _,
            match_case as _,
            find_next as _,
        );
    }
}

pub(super) fn stop_find(tab: &str, clear_selection: bool) {
    if let Some(host) = host_of(tab) {
        host.stop_finding(clear_selection as _);
    }
}

/// CEF zoom levels are steps of 20%: level = log1.2(factor).
pub(super) fn zoom(tab: &str, percent: u32) {
    let factor = f64::from(percent.clamp(25, 500)) / 100.0;
    if let Some(host) = host_of(tab) {
        host.set_zoom_level(factor.ln() / 1.2_f64.ln());
    }
}

pub(super) fn print(tab: &str) {
    if let Some(host) = host_of(tab) {
        host.print();
    }
}

/// Converts a standard paper format name into `(width, height)` in inches for `PdfPrintSettings`.
fn pdf_paper_dimensions_inches(format: Option<&str>) -> (f64, f64) {
    match format
        .map(|value| value.trim().to_ascii_lowercase())
        .as_deref()
    {
        Some("letter") => (8.5, 11.0),
        Some("legal") => (8.5, 14.0),
        Some("tabloid") => (11.0, 17.0),
        Some("ledger") => (17.0, 11.0),
        Some("a3") => (11.69, 16.54),
        Some("a4") => (8.27, 11.69),
        Some("a5") => (5.83, 8.27),
        Some("a6") => (4.13, 5.83),
        _ => (0.0, 0.0),
    }
}

fn pdf_print_settings(options: Option<&PrintPdfOptions>) -> PdfPrintSettings {
    let options = options.cloned().unwrap_or_default();
    let (paper_width, paper_height) = pdf_paper_dimensions_inches(options.format.as_deref());
    PdfPrintSettings {
        landscape: options.landscape as _,
        print_background: options.print_background as _,
        paper_width,
        paper_height,
        ..Default::default()
    }
}

pub(super) fn print_pdf(tab: &str, path: &str, options: Option<&PrintPdfOptions>) {
    let Some(host) = host_of(tab) else {
        emit(Event::PdfDone {
            tab: tab.to_string(),
            ok: false,
            path: path.to_string(),
        });
        return;
    };
    let settings = pdf_print_settings(options);
    let mut callback = PdfDone::new(tab.to_string());
    host.print_to_pdf(
        Some(&CefString::from(path)),
        Some(&settings),
        Some(&mut callback),
    );
}

pub(super) fn notification_permission(tab: &str, state: PagePermission) {
    if let Some(frame) = browser_of(tab).and_then(|browser| browser.main_frame()) {
        let script = notification_permission_script(state);
        frame.execute_java_script(Some(&CefString::from(script.as_str())), None, 0);
    }
}

/// The page's Notification shim reports over the console, which the engine already sees; each
/// line carries `nonce`, which only the main frame's shim knows.
fn shim_source(nonce: &str) -> String {
    let prefix = format!("{PAGE_MESSAGE_CONSOLE_PREFIX}{nonce}:");
    let post = format!(
        "(() => {{ const log = console.log.bind(console); return (message) => log({prefix:?} + message); }})()"
    );
    notification_shim(&post)
}

/// 128 random bits as hex, or `None` when the OS has no randomness to give.
fn new_nonce() -> Option<String> {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).ok()?;
    Some(format!("{:032x}", u128::from_le_bytes(bytes)))
}

/// The message of a shim console line carrying `nonce`; `None` for any other line.
fn page_message_body<'a>(line: &'a str, nonce: &str) -> Option<&'a str> {
    if nonce.is_empty() {
        return None;
    }
    line.strip_prefix(PAGE_MESSAGE_CONSOLE_PREFIX)?
        .strip_prefix(nonce)?
        .strip_prefix(':')
}

/// Installs the Notification shim, with a fresh nonce, when a tab's main frame starts loading
/// a document.
pub(super) fn on_load_start(browser: Option<&mut Browser>, frame: Option<&mut Frame>) {
    let (Some(browser), Some(frame)) = (browser, frame) else {
        return;
    };
    if frame.is_main() == 0 {
        return;
    }
    let Some(Key::Tab(tab)) = key_of(browser) else {
        return;
    };
    let Some(nonce) = new_nonce() else {
        SHIM_NONCES.with_borrow_mut(|nonces| nonces.remove(&tab));
        eprintln!(
            "ferryx-engine: no randomness for the notification shim nonce; shim not installed"
        );
        return;
    };
    let source = shim_source(&nonce);
    SHIM_NONCES.with_borrow_mut(|nonces| nonces.insert(tab, nonce));
    frame.execute_java_script(Some(&CefString::from(source.as_str())), None, 0);
}

/// The tab's browser closed: its shim nonce goes.
pub(super) fn forget_tab(tab: &str) {
    SHIM_NONCES.with_borrow_mut(|nonces| nonces.remove(tab));
}

/// Turns a Notification shim console line into [`Event::PageMessage`]; true when it was one.
/// Prefixed lines without the tab's current nonce are swallowed and dropped.
pub(super) fn on_console_message(
    browser: Option<&mut Browser>,
    message: Option<&CefString>,
) -> bool {
    let message = text(message);
    if !message.starts_with(PAGE_MESSAGE_CONSOLE_PREFIX) {
        return false;
    }
    let Some(browser) = browser else { return true };
    let Some(Key::Tab(tab)) = key_of(browser) else {
        return true;
    };
    let body = SHIM_NONCES.with_borrow(|nonces| {
        nonces
            .get(&tab)
            .and_then(|nonce| page_message_body(&message, nonce))
            .map(str::to_string)
    });
    let Some(body) = body else { return true };
    let url = browser
        .main_frame()
        .map(|frame| user_text(frame.url()))
        .unwrap_or_default();
    emit(Event::PageMessage {
        tab,
        url,
        message: body,
    });
    true
}

wrap_pdf_print_callback! {
    struct PdfDone {
        tab: String,
    }

    impl PdfPrintCallback {
        fn on_pdf_print_finished(&self, path: Option<&CefString>, ok: ::std::os::raw::c_int) {
            emit(Event::PdfDone { tab: self.tab.clone(), ok: ok != 0, path: text(path) });
        }
    }
}

wrap_download_handler! {
    pub(super) struct EngineDownloadHandler;

    impl DownloadHandler {
        fn can_download(
            &self,
            _browser: Option<&mut Browser>,
            _url: Option<&CefString>,
            _request_method: Option<&CefString>,
        ) -> ::std::os::raw::c_int {
            1
        }

        fn on_before_download(
            &self,
            browser: Option<&mut Browser>,
            download_item: Option<&mut DownloadItem>,
            suggested_name: Option<&CefString>,
            callback: Option<&mut BeforeDownloadCallback>,
        ) -> ::std::os::raw::c_int {
            let (Some(item), Some(callback)) = (download_item, callback) else { return 0 };
            let download = item.id();
            DOWNLOADS.with_borrow_mut(|downloads| {
                downloads.insert(
                    download,
                    Download { before: Some(callback.clone()), control: None, last_state: None, last_reported: 0, refused: false },
                )
            });
            emit(Event::DownloadBegin {
                download,
                tab: tab_of(browser),
                total: bytes(item.total_bytes()),
                url: user_text(item.url()),
                name: text(suggested_name),
            });
            1
        }

        fn on_download_updated(
            &self,
            _browser: Option<&mut Browser>,
            download_item: Option<&mut DownloadItem>,
            callback: Option<&mut DownloadItemCallback>,
        ) {
            let Some(item) = download_item else { return };
            let download = item.id();
            let state = state_of(item);
            let received = bytes(item.received_bytes()).unwrap_or(0);
            let report = DOWNLOADS.with_borrow_mut(|downloads| {
                let entry = downloads.get_mut(&download)?;
                if let Some(callback) = callback {
                    entry.control = Some(callback.clone());
                }
                if entry.refused && !finished(state) {
                    if let Some(control) = entry.control.as_ref() {
                        control.cancel();
                    }
                    return None;
                }
                let changed = entry.last_state != Some(state);
                let progressed = received.saturating_sub(entry.last_reported) >= PROGRESS_STEP_BYTES;
                if !changed && !progressed {
                    return None;
                }
                entry.last_state = Some(state);
                entry.last_reported = received;
                Some(())
            });
            if finished(state) {
                DOWNLOADS.with_borrow_mut(|downloads| downloads.remove(&download));
            }
            if report.is_some() {
                emit(Event::DownloadUpdate {
                    download,
                    received,
                    total: bytes(item.total_bytes()),
                    state,
                    path: user_text(item.full_path()),
                });
            }
        }
    }
}

wrap_find_handler! {
    pub(super) struct EngineFindHandler;

    impl FindHandler {
        fn on_find_result(
            &self,
            browser: Option<&mut Browser>,
            _identifier: ::std::os::raw::c_int,
            count: ::std::os::raw::c_int,
            _selection_rect: Option<&Rect>,
            active_match_ordinal: ::std::os::raw::c_int,
            final_update: ::std::os::raw::c_int,
        ) {
            let tab = tab_of(browser);
            if tab.is_empty() {
                return;
            }
            emit(Event::FindResult {
                tab,
                count: u32::try_from(count).unwrap_or(0),
                active: u32::try_from(active_match_ordinal).unwrap_or(0),
                final_update: final_update != 0,
            });
        }
    }
}

wrap_dialog_handler! {
    pub(super) struct EngineDialogHandler;

    impl DialogHandler {
        fn on_file_dialog(
            &self,
            browser: Option<&mut Browser>,
            mode: FileDialogMode,
            _title: Option<&CefString>,
            default_file_path: Option<&CefString>,
            accept_filters: Option<&mut CefStringList>,
            _accept_extensions: Option<&mut CefStringList>,
            _accept_descriptions: Option<&mut CefStringList>,
            callback: Option<&mut FileDialogCallback>,
        ) -> ::std::os::raw::c_int {
            let Some(callback) = callback else { return 0 };
            let tab = tab_of(browser);
            // Windows Ferryx has no tab for (DevTools, a stray) keep Chromium's own dialog.
            if tab.is_empty() {
                return 0;
            }
            let mode = if mode == FileDialogMode::OPEN_MULTIPLE {
                PaneFileDialogMode::OpenMultiple
            } else if mode == FileDialogMode::OPEN_FOLDER {
                PaneFileDialogMode::OpenFolder
            } else if mode == FileDialogMode::SAVE {
                PaneFileDialogMode::Save
            } else {
                PaneFileDialogMode::Open
            };
            let request = NEXT_DIALOG.get();
            NEXT_DIALOG.set(request.wrapping_add(1));
            FILE_DIALOGS.with_borrow_mut(|dialogs| dialogs.insert(request, callback.clone()));
            super::platform::allow_foreground_handoff();
            emit(Event::FileDialog {
                request,
                tab,
                mode,
                accept: list(accept_filters),
                default_path: text(default_file_path),
            });
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_lines_with_the_tabs_nonce_are_page_messages() {
        let nonce = new_nonce().unwrap();
        assert_eq!(nonce.len(), 32);
        assert_ne!(new_nonce().unwrap(), nonce);
        let line = format!("{PAGE_MESSAGE_CONSOLE_PREFIX}{nonce}:{{\"op\":\"request\"}}");
        assert_eq!(
            page_message_body(&line, &nonce),
            Some("{\"op\":\"request\"}")
        );
        assert!(shim_source(&nonce).contains(&format!("{PAGE_MESSAGE_CONSOLE_PREFIX}{nonce}:")));

        assert_eq!(
            page_message_body(
                &format!("{PAGE_MESSAGE_CONSOLE_PREFIX}{{\"op\":\"request\"}}"),
                &nonce
            ),
            None
        );
        assert_eq!(
            page_message_body(
                &format!("{PAGE_MESSAGE_CONSOLE_PREFIX}{}:{{}}", "0".repeat(32)),
                &nonce
            ),
            None
        );
        assert_eq!(
            page_message_body(&format!("{PAGE_MESSAGE_CONSOLE_PREFIX}{nonce}{{}}"), &nonce),
            None
        );
        assert_eq!(
            page_message_body(&format!("{PAGE_MESSAGE_CONSOLE_PREFIX}:{{}}"), ""),
            None
        );
        assert_eq!(
            page_message_body(
                &format!("x{PAGE_MESSAGE_CONSOLE_PREFIX}{nonce}:{{}}"),
                &nonce
            ),
            None
        );
    }

    #[test]
    fn pdf_print_settings_map_format_landscape_and_background_options() {
        let default_settings = pdf_print_settings(None);
        assert_eq!(default_settings.landscape, 0);
        assert_eq!(default_settings.print_background, 1);
        assert_eq!(default_settings.paper_width, 0.0);
        assert_eq!(default_settings.paper_height, 0.0);

        let a4_landscape = pdf_print_settings(Some(&PrintPdfOptions {
            format: Some("A4".into()),
            landscape: true,
            print_background: false,
        }));
        assert_eq!(a4_landscape.landscape, 1);
        assert_eq!(a4_landscape.print_background, 0);
        assert!((a4_landscape.paper_width - 8.27).abs() < 1e-6);
        assert!((a4_landscape.paper_height - 11.69).abs() < 1e-6);

        assert_eq!(pdf_paper_dimensions_inches(Some("letter")), (8.5, 11.0));
        assert_eq!(pdf_paper_dimensions_inches(Some("LEGAL")), (8.5, 14.0));
        assert_eq!(pdf_paper_dimensions_inches(Some("unknown")), (0.0, 0.0));
    }
}
