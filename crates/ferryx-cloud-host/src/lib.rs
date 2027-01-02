//! Cloud sandbox providers, the machine catalog, the idle lifecycle, the slot pool, relay
//! enrollment, the credential proxy/tunnel, and the `ferryx-cli cloud` command. Desktop Tauri
//! command wrappers stay in `ferryx`, which re-exports these modules as `ferryx_lib::cloud_host`.

pub mod bootstrap;
pub mod browser_preset;
pub mod catalog;
pub mod cli;
pub mod credential_proxy;
pub mod credential_rules;
pub mod enroll;
pub mod lifecycle;
pub mod pool;
pub mod provider;
pub mod proxy_tunnel;
pub mod reaper;
pub mod slots;
pub mod sync;
pub use ferryx_foundation::cloud_secrets as secrets;

/// The macOS launchd acceptance run for the reaper: an ignored test that drives the real
/// `launchctl` through the public lifecycle API. Run it on request with
/// `cargo test --manifest-path crates/ferryx-cloud-host/Cargo.toml --lib -- --ignored launchd_acceptance`.
#[cfg(all(test, target_os = "macos"))]
mod launchd_acceptance;

pub use browser_preset::{
    BrowserCloudProfileConfig, BrowserIdleKeepAlivePolicy, CloudBrowserPreset,
};
pub use provider::{
    Capabilities, CreateSandbox, ErrorKind, ExecResult, ListedSandbox, SandboxError, SandboxInfo,
    SandboxProvider, SandboxState, SshIdentity, SshTarget, Transport,
};
