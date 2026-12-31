#[cfg(feature = "desktop")]
pub mod account;
pub mod agent_accounts;
#[cfg(feature = "desktop")]
pub mod agent_control_settings;
pub mod agent_history;
#[cfg(feature = "desktop")]
pub mod agent_integration;
#[cfg(feature = "desktop")]
pub mod agent_prompt;
pub mod agents;
pub mod apple_speech;
#[cfg(feature = "desktop")]
pub mod browser;
pub mod browser_cli;
#[cfg(feature = "desktop")]
pub mod browser_engine;
#[cfg(feature = "desktop")]
pub mod browser_extensions;
#[cfg(feature = "desktop")]
pub mod browser_import;
#[cfg(feature = "desktop")]
pub mod browser_library;
#[cfg(feature = "desktop")]
pub mod browser_login;
#[cfg(feature = "desktop")]
pub mod browser_osr;
#[cfg(feature = "desktop")]
pub mod browser_parity;
#[cfg(feature = "desktop")]
pub mod browser_registry;
#[cfg(feature = "desktop")]
pub mod browser_sync;
#[cfg(feature = "desktop")]
pub mod browser_system;
#[cfg(feature = "desktop")]
pub mod browser_vault;
pub mod cli_install;
#[cfg(feature = "desktop")]
pub mod daemon_update;
#[cfg(feature = "desktop")]
pub mod dag;
pub mod debug;
#[cfg(feature = "desktop")]
pub mod default_browser;
#[cfg(feature = "desktop")]
pub mod design_feedback;
#[cfg(feature = "desktop")]
pub mod diagnostic_bundle;
#[cfg(feature = "desktop")]
pub mod diagnostics;
#[cfg(feature = "desktop")]
pub mod display_refresh;
pub mod error;
pub mod file_link;
#[cfg(feature = "desktop")]
pub mod file_open_with;
#[cfg(feature = "desktop")]
pub mod file_preview;
#[cfg(feature = "desktop")]
pub mod file_preview_contract;
// Not gated on `desktop`: headless daemons serve the phone worktree file read with these bounds.
pub mod file_preview_text;
#[cfg(feature = "desktop")]
pub mod github_issue;
// Not gated on `desktop`: the hub's lane pull-request sync runs in the headless daemon too, and it
// must reuse this module's one read-only `gh pr view` argv rather than build a second one. Only the
// Tauri command is `desktop`-gated (inside the module).
pub mod github_pr;
#[cfg(feature = "desktop")]
pub mod host;
#[cfg(feature = "desktop")]
pub mod mail;
#[cfg(feature = "desktop")]
pub mod mail_window;
#[cfg(feature = "desktop")]
pub mod mcp;
#[cfg(feature = "desktop")]
pub mod native_menu;
#[cfg(feature = "native-terminal")]
pub mod native_terminal;
#[cfg(all(feature = "desktop", not(feature = "native-terminal")))]
pub mod native_terminal_disabled;
#[cfg(feature = "native-terminal")]
pub mod native_terminal_hyperlink;
#[cfg(feature = "desktop")]
pub mod notifications;
#[cfg(feature = "desktop")]
pub mod paired_browser;
#[cfg(feature = "desktop")]
pub mod paired_forward;
pub mod paired_host;
#[cfg(test)]
pub mod pane_liveness_contract;
#[cfg(feature = "desktop")]
pub mod permissions;
#[cfg(feature = "desktop")]
pub mod preferences;
pub mod project;
#[cfg(feature = "desktop")]
pub mod project_remote;
#[cfg(all(feature = "local-split-qa", feature = "native-terminal"))]
pub mod qa_barrier;
#[cfg(feature = "desktop")]
pub mod reference_chat;
pub mod remote;
#[cfg(feature = "desktop")]
pub mod remote_approval;
#[cfg(feature = "desktop")]
pub mod remote_auto_trust;
#[cfg(feature = "desktop")]
pub mod remote_desktop;
#[cfg(feature = "remote-desktop")]
pub mod remote_desktop_codec;
#[cfg(all(feature = "desktop", feature = "remote-desktop"))]
pub mod remote_desktop_host;
#[cfg(all(feature = "desktop", feature = "remote-desktop"))]
pub mod remote_desktop_host_mic;
#[cfg(all(feature = "desktop", feature = "remote-desktop"))]
pub mod remote_desktop_media;
#[cfg(all(feature = "desktop", feature = "remote-desktop"))]
pub mod remote_desktop_mic;
#[cfg(feature = "remote-desktop")]
pub mod remote_desktop_stats;
#[cfg(all(feature = "desktop", feature = "remote-desktop"))]
pub mod remote_desktop_surface;
#[cfg(feature = "desktop")]
pub mod remote_drop;
pub mod remote_file;
#[cfg(feature = "desktop")]
pub mod remote_localhost_forward;
#[cfg(feature = "desktop")]
pub mod session;
pub mod ssh;
pub mod ssh_tunnel;
#[cfg(feature = "hub")]
pub mod summary;
#[cfg(feature = "desktop")]
pub mod supervisor;
#[cfg(feature = "desktop")]
pub mod supervisor_chat;
#[cfg(feature = "desktop")]
pub mod system_resources;
pub mod terminal;
#[cfg(feature = "desktop")]
pub mod terminal_grid;
#[cfg(feature = "desktop")]
pub mod theme;
#[cfg(feature = "desktop")]
pub mod updater;
pub mod vault_mcp;
#[cfg(feature = "desktop")]
pub mod vault_owner;
#[cfg(feature = "hub")]
pub mod voice_call;
#[cfg(feature = "desktop")]
pub mod window;
pub mod worktree;
pub mod worktree_custody;
#[cfg(feature = "desktop")]
pub mod worktree_disk;
#[cfg(all(test, feature = "desktop"))]
mod worktree_disk_tests;

pub(crate) use ferryx_foundation::blocking::run_blocking;

#[cfg(test)]
mod blocking_contract_tests;
#[cfg(all(test, unix, feature = "desktop"))]
mod tests;

pub use agents::*;
#[cfg(feature = "desktop")]
pub use browser::*;
#[cfg(feature = "desktop")]
pub use browser_import::*;
pub use cli_install::*;
#[cfg(feature = "desktop")]
pub use dag::*;
pub use debug::*;
#[cfg(feature = "desktop")]
pub use diagnostics::*;
pub use error::*;
#[cfg(feature = "desktop")]
pub use github_issue::*;
#[cfg(feature = "desktop")]
pub use github_pr::*;
#[cfg(feature = "desktop")]
pub use host::*;
#[cfg(feature = "desktop")]
pub use native_menu::*;
#[cfg(feature = "native-terminal")]
pub use native_terminal::*;
#[cfg(all(feature = "desktop", not(feature = "native-terminal")))]
pub use native_terminal_disabled::*;
#[cfg(feature = "native-terminal")]
pub use native_terminal_hyperlink::*;
#[cfg(feature = "desktop")]
pub use notifications::*;
#[cfg(feature = "desktop")]
pub use paired_browser::*;
#[cfg(feature = "desktop")]
pub use permissions::*;
#[cfg(feature = "desktop")]
pub use preferences::*;
pub use project::*;
pub use remote::*;
#[cfg(feature = "desktop")]
pub use remote_auto_trust::*;
#[cfg(feature = "desktop")]
pub use session::*;
pub use terminal::*;
#[cfg(feature = "desktop")]
pub use terminal_grid::*;
#[cfg(feature = "desktop")]
pub use theme::*;
pub use worktree::*;
#[cfg(feature = "desktop")]
pub use worktree_disk::*;
