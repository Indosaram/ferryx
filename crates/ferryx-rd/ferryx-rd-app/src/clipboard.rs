use std::{
    collections::hash_map::DefaultHasher,
    hash::{Hash, Hasher},
    sync::{mpsc, Arc, Mutex},
    thread,
};

use ferryx_rd_proto::{MAX_CLIPBOARD_TEXT_BYTES, MAX_CLIPBOARD_TEXT_CHUNK_TOTAL_BYTES};
use thiserror::Error;

pub const CLIPBOARD_POLL_INTERVAL: std::time::Duration = std::time::Duration::from_millis(500);
pub const CONCEALED_CLIPBOARD_TYPES: [&str; 2] = [
    "org.nspasteboard.ConcealedType",
    "org.nspasteboard.TransientType",
];

/// macOS Universal Clipboard (Handoff) marker placed on lazy cross-device pasteboard
/// promises. Reading payload bytes on these entries forces macOS to show its modal
/// "Pasting from <Device>..." download sheet and duplicates cross-host sync.
pub const UNIVERSAL_CLIPBOARD_TYPE: &str = "com.apple.is-remote-clipboard";

/// Returns `true` when `ty` marks a pasteboard entry that automatic clipboard sync
/// must skip before materializing its payload.
pub fn is_non_syncable_clipboard_type(ty: &str) -> bool {
    CONCEALED_CLIPBOARD_TYPES.contains(&ty) || ty == UNIVERSAL_CLIPBOARD_TYPE
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClipboardDecision {
    Unchanged,
    SuppressEcho,
    Duplicate,
    Concealed,
    Empty,
    Oversized,
    Send(String),
}

/// Pure clipboard echo-suppression state, separated from platform pasteboard I/O.
#[derive(Debug, Clone)]
pub struct ClipboardSynchronizer {
    last_change_count: u64,
    last_written_change_count: Option<u64>,
    last_text_hash: Option<u64>,
    max_text_bytes: usize,
}

impl ClipboardSynchronizer {
    pub fn new(initial_change_count: u64) -> Self {
        Self::with_max_bytes(initial_change_count, MAX_CLIPBOARD_TEXT_BYTES)
    }

    pub fn with_max_bytes(initial_change_count: u64, max_text_bytes: usize) -> Self {
        Self {
            last_change_count: initial_change_count,
            last_written_change_count: None,
            last_text_hash: None,
            max_text_bytes,
        }
    }

    /// Updates the maximum accepted UTF-8 text size based on whether the peer
    /// negotiated `Capabilities::CLIPBOARD_TEXT_CHUNK`.
    pub fn set_chunked_text_supported(&mut self, supported: bool) {
        self.max_text_bytes = if supported {
            MAX_CLIPBOARD_TEXT_CHUNK_TOTAL_BYTES as usize
        } else {
            MAX_CLIPBOARD_TEXT_BYTES
        };
    }

    pub fn max_text_bytes(&self) -> usize {
        self.max_text_bytes
    }

    /// Records a remote write and returns the modeled resulting change count.
    pub fn apply_remote(&mut self, text: &str) -> u64 {
        self.last_change_count = self.last_change_count.wrapping_add(1);
        self.last_written_change_count = Some(self.last_change_count);
        self.last_text_hash = Some(text_hash(text));
        self.last_change_count
    }

    pub fn record_remote_write(&mut self, text: &str, resulting_change_count: u64) {
        self.last_change_count = resulting_change_count;
        self.last_written_change_count = Some(resulting_change_count);
        self.last_text_hash = Some(text_hash(text));
    }

    pub fn poll(&mut self, change_count: u64, text: &str, types: &[&str]) -> ClipboardDecision {
        self.poll_inner(change_count, text, types, false)
    }

    pub fn poll_snapshot(&mut self, snapshot: &ClipboardSnapshot) -> ClipboardDecision {
        let type_refs: Vec<&str> = snapshot.types.iter().map(String::as_str).collect();
        self.poll_inner(
            snapshot.change_count,
            snapshot.text.as_deref().unwrap_or_default(),
            &type_refs,
            snapshot.oversized,
        )
    }

    /// Fast-path check using only the OS pasteboard sequence number before reading
    /// clipboard contents. Returns `Some(SuppressEcho | Unchanged)` when the caller
    /// can skip reading pasteboard payload bytes altogether.
    pub fn check_change_count(&mut self, change_count: u64) -> Option<ClipboardDecision> {
        if self.last_written_change_count == Some(change_count) {
            self.last_written_change_count = None;
            self.last_change_count = change_count;
            return Some(ClipboardDecision::SuppressEcho);
        }
        if change_count == self.last_change_count {
            return Some(ClipboardDecision::Unchanged);
        }
        None
    }

    fn poll_inner(
        &mut self,
        change_count: u64,
        text: &str,
        types: &[&str],
        oversized: bool,
    ) -> ClipboardDecision {
        if let Some(decision) = self.check_change_count(change_count) {
            return decision;
        }
        self.last_change_count = change_count;
        if types.iter().any(|ty| is_non_syncable_clipboard_type(ty)) {
            return ClipboardDecision::Concealed;
        }
        if oversized {
            return ClipboardDecision::Oversized;
        }
        if text.is_empty() {
            return ClipboardDecision::Empty;
        }
        let hash = text_hash(text);
        if self.last_text_hash == Some(hash) {
            return ClipboardDecision::Duplicate;
        }
        if text.len() > self.max_text_bytes {
            return ClipboardDecision::Oversized;
        }
        self.last_text_hash = Some(hash);
        ClipboardDecision::Send(text.to_owned())
    }
}

fn text_hash(text: &str) -> u64 {
    let mut hasher = DefaultHasher::new();
    text.hash(&mut hasher);
    hasher.finish()
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ClipboardSnapshot {
    pub change_count: u64,
    pub text: Option<String>,
    pub types: Vec<String>,
    /// True when the OS clipboard held text exceeding the platform read cap (2 MiB).
    pub oversized: bool,
}

#[derive(Debug, Error)]
pub enum ClipboardError {
    #[error("clipboard unavailable: {0}")]
    Unavailable(String),
}

pub trait PlatformClipboard: Send + Sync + 'static {
    /// Returns the OS pasteboard sequence number without reading payload bytes when
    /// the platform exposes one (macOS `changeCount`, Windows `GetClipboardSequenceNumber`).
    /// Returning `None` falls back to reading a full [`Self::snapshot`].
    fn change_count(&self) -> Option<u64> {
        None
    }
    fn snapshot(&self) -> Result<ClipboardSnapshot, ClipboardError>;
    fn set_text(&self, text: &str) -> Result<u64, ClipboardError>;
}

/// Polls a platform clipboard at the protocol's 500 ms cadence.
pub struct ClipboardMonitor<C: PlatformClipboard> {
    clipboard: Arc<C>,
    synchronizer: Arc<Mutex<ClipboardSynchronizer>>,
    stop: Option<mpsc::Sender<()>>,
    worker: Option<thread::JoinHandle<()>>,
}

impl<C: PlatformClipboard> ClipboardMonitor<C> {
    pub fn new(clipboard: C) -> Result<Self, ClipboardError> {
        let clipboard = Arc::new(clipboard);
        let initial_count = match clipboard.change_count() {
            Some(count) => count,
            None => clipboard.snapshot()?.change_count,
        };
        Ok(Self {
            clipboard,
            synchronizer: Arc::new(Mutex::new(ClipboardSynchronizer::new(initial_count))),
            stop: None,
            worker: None,
        })
    }

    pub fn apply_remote(&self, text: &str) -> Result<(), ClipboardError> {
        // Hold the synchronizer lock across the write and the record so the
        // polling worker cannot observe the remote text before it is recorded,
        // nor classify a pre-write snapshot against the post-write state.
        let mut state = self
            .synchronizer
            .lock()
            .map_err(|_| ClipboardError::Unavailable("clipboard state lock poisoned".to_owned()))?;
        let change_count = self.clipboard.set_text(text)?;
        state.record_remote_write(text, change_count);
        Ok(())
    }

    pub fn set_chunked_text_supported(&self, supported: bool) -> Result<(), ClipboardError> {
        self.synchronizer
            .lock()
            .map_err(|_| ClipboardError::Unavailable("clipboard state lock poisoned".to_owned()))?
            .set_chunked_text_supported(supported);
        Ok(())
    }

    pub fn poll_once(&self) -> Result<ClipboardDecision, ClipboardError> {
        let mut state = self
            .synchronizer
            .lock()
            .map_err(|_| ClipboardError::Unavailable("clipboard state lock poisoned".to_owned()))?;
        if let Some(change_count) = self.clipboard.change_count() {
            if let Some(decision) = state.check_change_count(change_count) {
                return Ok(decision);
            }
        }
        let snapshot = self.clipboard.snapshot()?;
        Ok(state.poll_snapshot(&snapshot))
    }

    pub fn start(
        &mut self,
        on_local_change: impl Fn(String) + Send + 'static,
    ) -> Result<(), ClipboardError> {
        if self.worker.is_some() {
            return Ok(());
        }
        let (stop_tx, stop_rx) = mpsc::channel();
        let clipboard = Arc::clone(&self.clipboard);
        let synchronizer = Arc::clone(&self.synchronizer);
        self.worker = Some(thread::spawn(move || loop {
            match stop_rx.recv_timeout(CLIPBOARD_POLL_INTERVAL) {
                Ok(()) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
                Err(mpsc::RecvTimeoutError::Timeout) => {}
            }
            // Snapshot and classify under one lock acquisition, then release it
            // before the callback so apply_remote cannot interleave between them.
            let decision = synchronizer.lock().ok().and_then(|mut state| {
                if let Some(change_count) = clipboard.change_count() {
                    if let Some(decision) = state.check_change_count(change_count) {
                        return Some(decision);
                    }
                }
                let snapshot = clipboard.snapshot().ok()?;
                Some(state.poll_snapshot(&snapshot))
            });
            if let Some(ClipboardDecision::Send(text)) = decision {
                on_local_change(text);
            }
        }));
        self.stop = Some(stop_tx);
        Ok(())
    }

    pub fn stop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

impl<C: PlatformClipboard> Drop for ClipboardMonitor<C> {
    fn drop(&mut self) {
        self.stop();
    }
}

#[derive(Debug, Default, Clone)]
pub struct MemoryClipboard {
    state: Arc<Mutex<ClipboardSnapshot>>,
}

impl PlatformClipboard for MemoryClipboard {
    fn snapshot(&self) -> Result<ClipboardSnapshot, ClipboardError> {
        Ok(self
            .state
            .lock()
            .expect("memory clipboard poisoned")
            .clone())
    }

    fn set_text(&self, text: &str) -> Result<u64, ClipboardError> {
        let mut state = self.state.lock().expect("memory clipboard poisoned");
        state.change_count = state.change_count.wrapping_add(1);
        state.text = Some(text.to_owned());
        state.types = vec!["public.utf8-plain-text".to_owned()];
        state.oversized = false;
        Ok(state.change_count)
    }
}

#[cfg(target_os = "macos")]
pub mod platform {
    use std::ffi::c_void;

    use objc2_app_kit::{NSPasteboard, NSPasteboardContentsOptions, NSPasteboardTypeString};
    use objc2_foundation::NSString;

    use super::{
        is_non_syncable_clipboard_type, ClipboardError, ClipboardSnapshot, PlatformClipboard,
    };

    #[link(name = "objc")]
    extern "C" {
        fn objc_autoreleasePoolPush() -> *mut c_void;
        fn objc_autoreleasePoolPop(pool: *mut c_void);
        fn objc_getClass(name: *const std::ffi::c_char) -> *const c_void;
        fn sel_registerName(name: *const std::ffi::c_char) -> *const c_void;
        fn objc_msgSend(obj: *const c_void, sel: *const c_void) -> *const c_void;
    }

    /// Queries `+[NSPasteboard generalPasteboard]` without panicking when
    /// AppKit returns `nil` (non-Aqua / detached WindowServer session).
    /// Must be called inside `autoreleasepool`; the borrowed reference stays
    /// valid for the pool's lifetime.
    unsafe fn general_pasteboard<'a>() -> Result<&'a NSPasteboard, ClipboardError> {
        let cls = objc_getClass(c"NSPasteboard".as_ptr());
        if cls.is_null() {
            return Err(ClipboardError::Unavailable(
                "NSPasteboard class unavailable".to_owned(),
            ));
        }
        let sel = sel_registerName(c"generalPasteboard".as_ptr());
        let raw = objc_msgSend(cls, sel);
        if raw.is_null() {
            return Err(ClipboardError::Unavailable(
                "macOS pasteboard unavailable in this session".to_owned(),
            ));
        }
        Ok(&*raw.cast::<NSPasteboard>())
    }

    struct AutoreleasePoolGuard(*mut c_void);

    impl Drop for AutoreleasePoolGuard {
        fn drop(&mut self) {
            // SAFETY: paired with `objc_autoreleasePoolPush` on the same thread.
            unsafe { objc_autoreleasePoolPop(self.0) };
        }
    }

    /// Runs `f` inside a fresh Objective-C autorelease pool so background
    /// `NSPasteboard` polling never leaks autoreleased AppKit objects.
    fn autoreleasepool<R>(f: impl FnOnce() -> R) -> R {
        // SAFETY: `objc_autoreleasePoolPush` returns an opaque pool token drained on drop.
        let _guard = AutoreleasePoolGuard(unsafe { objc_autoreleasePoolPush() });
        f()
    }

    #[derive(Debug, Default, Clone, Copy)]
    pub struct SystemClipboard;

    impl PlatformClipboard for SystemClipboard {
        fn change_count(&self) -> Option<u64> {
            autoreleasepool(|| {
                // SAFETY: called inside `autoreleasepool`; `pasteboard` is only borrowed here.
                unsafe { general_pasteboard().ok().map(|pb| pb.changeCount() as u64) }
            })
        }

        fn snapshot(&self) -> Result<ClipboardSnapshot, ClipboardError> {
            autoreleasepool(|| {
                // SAFETY: called inside `autoreleasepool`; `pasteboard` is only borrowed here.
                let pasteboard = unsafe { general_pasteboard()? };
                let change_count = pasteboard.changeCount() as u64;
                let types: Vec<String> = pasteboard
                    .types()
                    .map(|types| {
                        types
                            .to_vec()
                            .into_iter()
                            .map(|ty| ty.to_string())
                            .collect()
                    })
                    .unwrap_or_default();
                if types.iter().any(|ty| is_non_syncable_clipboard_type(ty)) {
                    return Ok(ClipboardSnapshot {
                        change_count,
                        text: None,
                        types,
                        oversized: false,
                    });
                }
                let text = unsafe { pasteboard.stringForType(NSPasteboardTypeString) }
                    .map(|text| text.to_string());
                Ok(ClipboardSnapshot {
                    change_count,
                    text,
                    types,
                    oversized: false,
                })
            })
        }

        fn set_text(&self, text: &str) -> Result<u64, ClipboardError> {
            autoreleasepool(|| {
                // SAFETY: called inside `autoreleasepool`; `pasteboard` is only borrowed here.
                let pasteboard = unsafe { general_pasteboard()? };
                let text = NSString::from_str(text);
                // Keep synced remote writes local to this Mac so macOS Universal Clipboard
                // does not bounce them back to the peer.
                pasteboard
                    .prepareForNewContentsWithOptions(NSPasteboardContentsOptions::CurrentHostOnly);
                unsafe {
                    if !pasteboard.setString_forType(&text, NSPasteboardTypeString) {
                        return Err(ClipboardError::Unavailable(
                            "AppKit rejected the string write".to_owned(),
                        ));
                    }
                    Ok(pasteboard.changeCount() as u64)
                }
            })
        }
    }
}
