//! Local daemon credential authority. Run filesystem methods on a blocking worker.
pub mod account_reconcile;
pub mod attach;
pub mod client;
pub mod direct;
pub mod direct_autotrust;
pub mod direct_client;
pub mod direct_connect;
pub mod direct_metrics;
pub mod direct_route;
pub mod direct_trust;
pub mod direct_wire;
pub mod file_read;
pub mod file_tree;
pub mod file_write;
pub mod fleet_watcher;
pub mod home_route;
pub mod inventory;
pub mod local_route;
pub mod path_select;
pub mod platform_view;
pub mod projects;
pub mod reachability;
pub mod relay_mux;
pub(crate) mod resume_link;
pub mod route_view;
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
