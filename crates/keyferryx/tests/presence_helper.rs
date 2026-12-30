use keyferryx_core::presence::{HelperPresence, Presence, PresenceError};
use std::path::Path;
use std::process::{Command, Output};
use std::time::Duration;

fn helper(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_keyferryx"))
        .args(args)
        .env("KEYFERRYX_PRESENCE_NONCE", "test-child-nonce")
        .output()
        .unwrap()
}

#[test]
fn helper_timeout_is_one_nonce_bound_json_line() {
    // Given
    let args = ["presence-helper", "--reason", "test", "--timeout", "0"];
    // When
    let output = helper(&args);
    // Then
    assert_eq!(output.status.code(), Some(3));
    assert!(output.stderr.is_empty());
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        "{\"nonce\":\"test-child-nonce\",\"result\":\"timeout\",\"method\":null,\"detail\":null}\n"
    );
}

#[test]
fn helper_rejects_invalid_options_without_prompting() {
    // Given
    let cases = [
        vec!["presence-helper", "--reason", "test", "--timeout", "NaN"],
        vec!["presence-helper", "--reason", "test", "--timeout", "-1"],
        vec!["presence-helper", "--reason", "test"],
        vec![
            "presence-helper",
            "--reason",
            "test",
            "--timeout",
            "0",
            "--timeout",
            "1",
        ],
    ];
    for args in cases {
        // When
        let output = helper(&args);
        // Then
        assert_eq!(output.status.code(), Some(4));
        let line = String::from_utf8(output.stdout).unwrap();
        assert_eq!(line.lines().count(), 1);
        assert!(line.contains("\"result\":\"failed\""));
    }
}

#[test]
fn helper_refuses_to_prompt_without_parent_nonce() {
    // Given
    let mut command = Command::new(env!("CARGO_BIN_EXE_keyferryx"));
    command.args(["presence-helper", "--reason", "test", "--timeout", "1"]);
    command.env_remove("KEYFERRYX_PRESENCE_NONCE");
    // When
    let output = command.output().unwrap();
    // Then
    assert_eq!(output.status.code(), Some(4));
    assert!(String::from_utf8(output.stdout)
        .unwrap()
        .contains("\"result\":\"failed\""));
}

#[test]
fn helper_parent_enforces_zero_deadline() {
    // Given
    let presence = HelperPresence::new(Path::new(env!("CARGO_BIN_EXE_keyferryx")));
    // When
    let result = presence.confirm("test", Duration::ZERO);
    // Then
    assert_eq!(result, Err(PresenceError::Timeout));
}
