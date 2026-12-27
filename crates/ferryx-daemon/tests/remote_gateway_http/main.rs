#![allow(unused_imports, dead_code)]

#[path = "../remote_support/mod.rs"]
mod remote_support;

pub use remote_support::*;

mod server_tests;
mod same_device_reconnect_tests;
mod filesystem_tests;
mod worktree_file_read_tests;
mod repo_discovery_tests;
mod resources_api_tests;
mod layout_route_tests;
mod capability_tests;
mod holder_label_http_tests;
mod headless_browser_route_tests;
mod session_attention_privacy_tests;
mod machine_owner_socket_tests;
