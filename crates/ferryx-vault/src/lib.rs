//! The parts of Ferryx's keyferryx vault that do not depend on the daemon, the paired hosts or the
//! remote gateway: cloud provider secrets, device sync and join, browser-sync keys, the store lock
//! and MCP registration. The broker host, owner IPC and remote leases stay in `ferryx`.

pub mod browser_sync_keys;
pub mod cloud_run_secret;
pub mod cloud_secrets;
pub mod device_sync;
pub mod joiner;
pub mod joiner_cli;
pub mod mcp_register;
pub mod store_lock;
mod vault_home;

pub use vault_home::vault_home;
