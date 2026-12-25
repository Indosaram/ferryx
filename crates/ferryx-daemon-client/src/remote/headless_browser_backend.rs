//! The daemon's own browser: Chromium tabs painted off screen, for remote clients of a machine
//! with no desktop app attached.
//!
//! The daemon starts `ferryx_engine` as a subprocess with no parent window
//! (`cef_engine::HEADLESS_PARENT`: the engine's switches and sandbox settings are the desktop's)
//! under its own profile, `<data>/browser-profiles/remote-headless`. No desktop profile uses
//! that directory, so a desktop app that starts later never meets its profile lock, and the
//! headless tabs keep running beside the desktop's own.
//!
//! Each tab is a session of this backend's own `BrowserManager`, served through the same
//! [`InProcessBrowserServiceBackend`] the desktop serves its tabs with: viewers, frame capture,
//! the `RemoteDriverBroker` lease and the command fences are unchanged. Frames are the tab's
//! off-screen copy (`cef_engine::headless_osr`, whose buffer layout checks apply), encoded per
//! viewer; commands become engine commands or the page scripts the desktop runs.
//!
//! [`DaemonBrowserBackend`] is what the daemon's gateway serves: the desktop app's browser while
//! one is attached, and the headless tabs, told apart by their id prefix.
//!
//! Headless tabs live outside the desktop's sharing scope. Every one is registered under the
//! fixed [`headless_scope`], and the daemon lists, commands and closes them under that scope
//! whatever workspace the desktop publishes. A desktop app that attaches later therefore neither
//! hides nor closes them: they keep running on their own profile until a remote client (or the
//! engine) closes them, and with them their engine tab and awake lease.

/// Advertised in `/api/v1/capabilities` to a Control device of a host that opens headless tabs
/// (`POST /api/v1/browser/sessions`) and installs their engine.
pub const HEADLESS_BROWSER_CAPABILITY: &str = "browserHeadlessV1";
