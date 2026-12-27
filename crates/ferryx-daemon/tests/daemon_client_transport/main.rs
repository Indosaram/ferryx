#[path = "../support/mod.rs"]
#[allow(dead_code)]
mod support;

#[cfg(unix)]
mod paired_host_compatibility_tests;

mod local_split_transport_tests;
mod local_control_isolation_tests;

#[cfg(unix)]
mod tunnel_dispatch_tests;

#[cfg(unix)]
mod tunnel_forwarding_tests;

mod git_shim_install_tests;
mod git_hook_install_tests;
mod update_pending_tests;
mod recovery_consistency_tests;
