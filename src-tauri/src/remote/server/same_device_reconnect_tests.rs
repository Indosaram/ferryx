use crate::daemon::session_service::DaemonSessionService;

#[test]
fn same_device_reconnect_takes_over_own_occupancy_lease() {
    let mut controllers = std::collections::HashMap::new();
    let relayed = DaemonSessionService::acquire_machine_controller_with(
        &mut controllers,
        "pane",
        "phone",
        false,
    )
    .expect("first attach");
    // The relayed socket is still connected, so its lease is reserved.
    assert!(controllers["pane"].reserved());
    assert_eq!(
        DaemonSessionService::machine_controller_holder(&controllers, "pane", "phone", false),
        None
    );

    let direct = DaemonSessionService::acquire_machine_controller_with(
        &mut controllers,
        "pane",
        "phone",
        false,
    )
    .expect("a same-device reconnect is never CONTROL_CONFLICT");
    assert_eq!(direct.generation, relayed.generation + 1);
    assert!(*relayed.cancelled.borrow(), "the relayed socket is fenced");
    assert!(!*direct.cancelled.borrow());
    assert_eq!(controllers["pane"].device, "phone");

    // Another device is still refused while the direct socket holds the pane.
    assert_eq!(
        DaemonSessionService::acquire_machine_controller_with(
            &mut controllers,
            "pane",
            "laptop",
            false
        )
        .err()
        .as_deref(),
        Some("CONTROL_CONFLICT")
    );
}
