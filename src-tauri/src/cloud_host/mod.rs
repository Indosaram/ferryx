//! Disposable cloud machines on external providers: re-exports `crates/ferryx-cloud-host` and
//! retains the desktop Tauri command wrappers in [`cli`].

pub mod cli;

pub use ferryx_cloud_host::{
    bootstrap, catalog, enroll, lifecycle, pool, provider, reaper, secrets, slots, sync,
};
pub use ferryx_cloud_host::{
    Capabilities, CreateSandbox, ErrorKind, ExecResult, ListedSandbox, SandboxError, SandboxInfo,
    SandboxProvider, SandboxState, SshIdentity, SshTarget, Transport,
};
