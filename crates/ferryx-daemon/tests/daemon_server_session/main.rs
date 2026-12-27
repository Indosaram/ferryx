#[path = "../support/mod.rs"]
#[allow(dead_code)]
mod support;

#[cfg(unix)]
mod session_service_machine_tests;

#[cfg(unix)]
mod wip_desktop_inventory_tests;

#[cfg(target_os = "macos")]
mod session_service_crash_tests;

#[cfg(unix)]
mod protocol_release_tests;

mod instance_lock_deadline_tests;
mod layout_store_tests;
mod prompt_changed_event_tests;

#[cfg(unix)]
mod agent_integration_tests;
