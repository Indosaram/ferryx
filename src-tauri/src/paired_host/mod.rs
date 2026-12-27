//! Local daemon credential authority. Run filesystem methods on a blocking worker.
pub use ferryx_paired_host::{
    direct, direct_connect, direct_metrics, direct_route, direct_wire, local_route, path_select,
    relay_mux, resume_link, route_view,
};
pub use ferryx_paired_host_runtime::{
    account_reconcile, attach, client, direct_autotrust, direct_client, direct_trust, file_read,
    file_tree, file_write, fleet_watcher, home_route, inventory, platform_view, projects,
    reachability, secure_http, service, socket_forward, ssh_config, ssh_forward, upload,
};

#[cfg(test)]
pub(crate) mod test_e2e_relay;

#[cfg(test)]
mod client_tests;

#[cfg(test)]
mod probe_tests;

#[cfg(test)]
mod proxy_tests;

#[cfg(test)]
mod platform_view_tests;

#[cfg(test)]
mod ssh_forward_tests;

#[cfg(test)]
mod route_view_wire_tests;
