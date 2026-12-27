pub mod browser_admission;
pub mod browser_agent_ws_proto;
pub mod browser_backend;
pub mod browser_command_service;
pub mod browser_ws;
pub mod headless_browser_backend;

pub use browser_admission::{
    AdmissionController, AdmissionOutcome, DriverBroker, DriverLease, SubscriberQueue,
    MAX_CAPTURED_BROWSERS, MAX_GLOBAL_DRIVERS, MAX_VIEWERS_PER_BROWSER,
};
pub use browser_backend::{
    BoxFuture, BrowserCapabilities, BrowserCommandContext, BrowserCommandResult,
    BrowserRemoteState, DesktopScope, InProcessBrowserServiceBackend, InProcessTestBackend,
    LocalIpcBrowserBackend, RemoteBrowserBackend, RemoteBrowserError, RemoteBrowserSessionSummary,
    UnavailableBrowserBackend,
};
pub use browser_ws::{BrowserWsSession, WsConnectionState};
