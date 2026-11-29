use std::process::Command;

#[test]
fn example_prints_only_a_public_recipient_when_memory_storage_is_selected() {
    // Given
    let mut command = Command::new(env!("CARGO"));
    command.args([
        "run",
        "--quiet",
        "--example",
        "identity_roundtrip",
        "--",
        "--memory",
    ]);
    // When
    let output = command.output().unwrap();
    // Then
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let public = String::from_utf8(output.stdout).unwrap();
    assert!(public.trim().parse::<age::x25519::Recipient>().is_ok());
    assert_eq!(public.lines().count(), 1);
}

#[test]
fn example_rejects_invalid_device_id_before_opening_keystore() {
    // Given
    let mut command = Command::new(env!("CARGO"));
    command.args([
        "run",
        "--quiet",
        "--example",
        "identity_roundtrip",
        "--",
        "invalid-id",
    ]);
    // When
    let output = command.output().unwrap();
    // Then
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
}
