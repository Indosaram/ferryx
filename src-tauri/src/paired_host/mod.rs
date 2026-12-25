//! Local daemon credential authority. Run filesystem methods on a blocking worker.
pub use ferryx_paired_host::{
    direct, direct_connect, direct_metrics, direct_route, direct_wire, local_route, path_select,
    relay_mux, resume_link, route_view,
};
pub mod account_reconcile;
pub mod attach;
pub mod client;
pub mod direct_autotrust;
pub mod direct_client;
pub mod direct_trust;
pub mod file_read;
pub mod file_tree;
pub mod file_write;
pub mod fleet_watcher;
pub mod home_route;
pub mod inventory;
pub mod platform_view;
pub mod projects;
pub mod reachability;
pub mod secure_http;
pub mod service;
pub mod socket_forward;
pub mod ssh_config;
pub mod ssh_forward;
pub mod upload;

#[cfg(test)]
pub(crate) mod test_e2e_relay;

#[cfg(test)]
mod proxy_tests;

#[cfg(test)]
mod inventory_tests;

#[cfg(test)]
mod platform_view_tests;

#[cfg(all(test, unix))]
mod native_ambiguity_tests;

// Integration tests of the extracted direct path that need the machine client and paired service.
#[cfg(test)]
mod direct_liveness_tests;

#[cfg(test)]
mod route_view_wire_tests;
