// Extracted from route_tests.rs: requires crate::ipc::remote::{RemoteGatewayManager, set_device_permission}.
use std::sync::Arc;

#[tokio::test]
async fn a_device_downgraded_from_the_desktop_can_no_longer_type() {
    let fixture = fixture().await;
    // A Mirror device on a pane Mirror can see: the fixture pane is machine-only (NOT_FOUND for
    // Mirror), and Machine scope cannot be lowered to View.
    let desktop = fixture.spawn_desktop_pane();
    let pin = fixture
        .state
        .auth_manager
        .issue_mirror_test_grant(DevicePermission::Control);
    let (phone, device) = fixture
        .state
        .auth_manager
        .exchange_pairing_code(&pin, "reference-route-phone")
        .expect("phone token");
    // The pre-change role is read from the token rather than by typing: a typed turn waits on the
    // pane's own writer, which is the platform's PTY and not what this test is about.
    assert_eq!(
        fixture
            .state
            .auth_manager
            .validate_token(&phone)
            .expect("phone")
            .permission,
        DevicePermission::Control
    );

    let manager = crate::ipc::remote::RemoteGatewayManager::new(Arc::clone(&fixture.state));
    let changed = crate::ipc::remote::set_device_permission(
        &manager,
        device.id.clone(),
        DevicePermission::View,
    )
    .await
    .expect("desktop role change");
    assert_eq!(changed.permission, DevicePermission::View);

    let (status, body) = fixture
        .server
        .request(
            "POST",
            &fixture.route_for(&desktop, "submit"),
            Some(&phone),
            Some(&fixture.retarget(
                &fixture.mutation(
                    &uuid::Uuid::new_v4().to_string(),
                    serde_json::json!({ "text": "never typed\n", "origin": "chat" }),
                ),
                &desktop,
            )),
        )
        .await;
    assert_eq!(status, 403, "a downgraded device must not type: {body}");
    assert!(body.contains("FORBIDDEN"), "{body}");
    fixture.server.stop().await;
}
