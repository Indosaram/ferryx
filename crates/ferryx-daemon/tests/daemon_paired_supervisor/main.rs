#[path = "../support/mod.rs"]
#[allow(dead_code)]
mod support;

#[cfg(feature = "hub")]
mod supervisor_lease_client_tests;

mod sidebar_snapshot_tests;

#[cfg(unix)]
mod live_inventory_paired_tests;

#[cfg(feature = "hub")]
mod paired_fleet_standby_tests;

#[cfg(unix)]
mod a03_gateway_fixture;

#[cfg(unix)]
mod a04_shared_services_tests;

mod ssh_grant_gateway_tests;
mod paired_fleet_tests;

#[cfg(unix)]
mod remote_ssh_tests;

mod gateway_switch_tests;
mod live_relay_apply_tests;

#[cfg(unix)]
mod paired_host_native_tests;

mod a05_compatibility_tests;
