#![allow(unused_imports, dead_code)]

#[path = "../remote_support/mod.rs"]
mod remote_support;

pub use remote_support::*;

mod remote_tests;
#[cfg(unix)]
mod security_tests;
#[cfg(unix)]
mod security_socket_tests;
#[cfg(unix)]
mod resize_security_tests;
#[cfg(unix)]
mod ssh_exposure_security_tests;
#[cfg(unix)]
mod continuity_security_tests;
#[cfg(unix)]
mod ssh_tests;
#[cfg(unix)]
mod machine_auth_tests;
#[cfg(unix)]
mod cloud_socket_forward_tests;
mod exec_api_tests;
mod tcp_forward_tests;
mod machine_grant_admission_tests;
mod machine_agent_state_tests;
#[cfg(unix)]
mod dag_paired_tests;
mod machine_dag_paired_tests;
mod relay_e2e_unit_tests;
mod home_relay_client_moves;
