//! Consolidated integration test binary for `ferryx_lib`.
//!
//! Consolidating 95 standalone integration test files into a single test binary links
//! `ferryx_lib` and shared test support modules once instead of 95 times, cutting link time
//! and target disk footprint by >25x while preserving every `<suite>::<test>` module path.
#![allow(dead_code)]

pub(crate) mod support {
    #[cfg(unix)]
    #[allow(dead_code, unused_imports)]
    pub(crate) mod a10_observed_listener;
    #[cfg(unix)]
    #[allow(dead_code, unused_imports)]
    pub(crate) mod account_grant;
    #[allow(dead_code, unused_imports)]
    pub(crate) mod account_store_scan;
    #[allow(dead_code, unused_imports)]
    pub(crate) mod e2e_device;
    #[allow(dead_code, unused_imports)]
    pub(crate) mod free_port;
    #[allow(dead_code, unused_imports)]
    pub(crate) mod ghostty_header_abi;
    #[allow(dead_code, unused_imports)]
    pub(crate) mod hermetic_home;
    #[cfg(unix)]
    #[allow(dead_code, unused_imports)]
    pub(crate) mod machine_owner_socket;
    #[allow(dead_code, unused_imports)]
    pub(crate) mod paired_daemon_fixture;
    #[allow(dead_code, unused_imports)]
    pub(crate) mod private_supervisor;
    #[allow(dead_code, unused_imports)]
    pub(crate) mod relay_base_client;
    #[allow(dead_code, unused_imports)]
    pub(crate) mod relay_clients;
    #[allow(dead_code, unused_imports)]
    pub(crate) mod relay_suite;
    #[cfg(target_os = "macos")]
    #[allow(dead_code, unused_imports)]
    pub(crate) mod session_metadata_provider;
}

#[path = "."]
pub(crate) mod helpers {
    #[cfg(not(a10_wire_red))]
    #[allow(dead_code)]
    #[path = "../../crates/ferryx-remote-core/src/terminal_wire.rs"]
    pub(crate) mod a10_terminal_wire;

    #[allow(dead_code)]
    #[path = "../native_terminal/build_ghostty.rs"]
    pub(crate) mod build_ghostty;

    #[allow(dead_code)]
    #[path = "../../crates/ferryx-notify/src/waiter_registry.rs"]
    pub(crate) mod waiter_registry;

    #[allow(dead_code)]
    #[path = "../build_platform.rs"]
    pub(crate) mod build_platform;
}

mod a10_output_budget;
#[cfg(unix)]
mod a10_output_budget_pty;
#[cfg(unix)]
mod a10_output_live_socket;
mod a10_output_socket;
mod a10_terminal_wire_codec;
mod account_enroll_flow;
mod app_menu_contract;
mod attach_handshake_hides_sentinel_from_relay;
#[cfg(unix)]
mod backend_hardening;
mod clean_dev_resource_contract;
#[cfg(feature = "desktop")]
mod cli_dispatch_parity;
mod cli_help_version;
#[cfg(all(unix, feature = "hub"))]
mod command_guard_shim;
#[cfg(unix)]
mod daemon_crash_supervisor_acceptance;
#[cfg(unix)]
mod daemon_crash_supervisor_real_keeper_acceptance;
mod daemon_duplicate_prevention;
#[cfg(unix)]
mod daemon_handover_contract;
#[cfg(unix)]
mod daemon_handover_transfer_contract;
#[cfg(unix)]
mod daemon_legacy_socket_path;
#[cfg(unix)]
mod daemon_persistence_contract;
mod daemon_update_pending_contract;
mod e2e_agent_workflow;
mod ghostty_abi_contract;
mod ghostty_build_contract;
pub(crate) mod ghostty_build_info_ffi;
#[cfg(unix)]
mod ipc_hardening_contract;
#[cfg(target_os = "macos")]
mod keeper_adopt_real_launchd;
mod machine_catalog_persistence;
mod machine_events;
#[cfg(unix)]
mod machine_owner_handover;
mod machine_prunable_preview;
mod machine_session_metadata;
mod machine_sessions;
mod machine_terminal_stream;
mod machine_worktree_legacy_bounds;
#[cfg(unix)]
mod machine_worktree_transports;
mod machine_worktrees;
mod macos_dev_bundle_contract;
mod native_terminal_capability_contract;
#[cfg(feature = "native-terminal")]
mod native_terminal_child_surface_contract;
mod native_terminal_composition_contract;
#[cfg(all(feature = "native-terminal", target_os = "macos"))]
mod native_terminal_drag_drop_coordinates;
mod native_terminal_engine_contract;
mod native_terminal_ghostty_search_contract;
#[cfg(feature = "native-terminal")]
mod native_terminal_glyph_raster_contract;
#[cfg(feature = "native-terminal")]
mod native_terminal_images;
mod native_terminal_input_boundary_contract;
#[cfg(feature = "native-terminal")]
mod native_terminal_placeholder_images;
mod native_terminal_recovery_contract;
mod native_terminal_renderer_contract;
mod native_terminal_surface_host_contract;
mod native_terminal_wayland_subsurface_contract;
#[cfg(feature = "desktop")]
mod notification_seam_e2e;
mod notification_waiter_registry;
mod paired_daemon_fixture;
mod paired_daemon_native_proxy;
mod permissions_contract;
mod platform_build_contract;
#[cfg(unix)]
mod pty_input_cancellation;
#[cfg(unix)]
mod pty_receiver_cleanup;
mod pty_survives_enrollment;
#[cfg(windows)]
mod q4_windows_paths;
#[cfg(unix)]
mod relay_mixed_versions;
#[cfg(unix)]
mod relay_node_processes;
mod relay_pairing_generation_regression;
#[cfg(unix)]
mod relay_resume_matrix;
mod relay_two_node;
mod remote_project_public_contract;
#[cfg(unix)]
mod rorca_native_contract;
mod session_persistence_integration;
mod ssh_browse_live;
mod ssh_forward_uses_daemon_gateway;
#[cfg(unix)]
mod ssh_grant_owner_socket;
mod ssh_posix_live;
mod ssh_project_identity_live;
#[cfg(unix)]
mod ssh_tunnel_daemon;
mod ssh_windows_live;
mod superlogical_snapshot_codec;
#[cfg(feature = "native-terminal")]
mod terminal_history_recovery;
mod terminal_history_retention;
#[cfg(feature = "native-terminal")]
mod terminal_image_environment;
#[cfg(feature = "native-terminal")]
mod terminal_image_scrollback_repro;
#[cfg(feature = "native-terminal")]
mod terminal_live_session_replay_probe;
#[cfg(feature = "native-terminal")]
mod terminal_scrollback_integrity_probe;
mod terminal_selection_survival_regression;
mod terminal_throughput_regression;
#[cfg(unix)]
mod tm_fault_injection;
mod tm_security_privacy;
mod tm_worktree_land_races;
mod updater_config_contract;
#[cfg(desktop)]
mod updater_endpoint_contract;
#[cfg(unix)]
mod vault_security;
mod windows_edge_probe_contract;
mod windows_window_opacity_contract;
mod worktree_safety;
