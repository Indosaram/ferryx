//! Local paired-host daemon credential authority, E2E machine client, fleet watcher, SSH
//! daemon routing, and pure host-resolution helpers. `ferryx`'s `paired_host`, `ssh::daemon_route`,
//! `cli::host_ref`, `ipc::ssh`, `ipc::terminal`, and `terminal::paired_daemon` re-export these
//! modules.

pub use ferryx_paired_host::{
    direct, direct_connect, direct_metrics, direct_route, direct_wire, local_route, path_select,
    relay_mux, resume_link, route_view,
};

pub mod account_reconcile;
pub mod attach;
pub mod client;
pub mod client_error_map;
pub mod daemon_route;
pub mod dag_watch;
pub mod direct_autotrust;
pub mod direct_client;
pub mod direct_trust;
pub mod file_read;
pub mod file_tree;
pub mod file_write;
pub mod fleet_watcher;
pub mod home_route;
pub mod host_ref;
pub mod inventory;
pub mod platform_view;
pub mod projects;
pub mod rd_share;
pub mod reachability;
pub mod secure_http;
pub mod service;
pub mod socket_forward;
pub mod ssh_config;
pub mod ssh_forward;
pub mod ssh_install;
pub mod terminal_transport;
pub mod upload;

#[cfg(any(test, feature = "test-support"))]
pub mod test_e2e_relay;

#[cfg(test)]
mod inventory_tests;

#[cfg(all(test, unix))]
mod native_ambiguity_tests;

#[cfg(test)]
mod direct_liveness_tests;
