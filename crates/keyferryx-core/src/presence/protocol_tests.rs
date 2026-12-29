use super::*;

#[test]
fn parser_accepts_valid_child_results() {
    // Given
    let cases = [
        (
            "ok",
            Some(PresenceMethod::Polkit),
            None,
            0,
            Ok(PresenceMethod::Polkit),
        ),
        ("denied", None, None, 3, Err(PresenceError::Denied)),
        ("timeout", None, None, 3, Err(PresenceError::Timeout)),
        (
            "unavailable",
            None,
            Some("absent"),
            4,
            Err(PresenceError::Unavailable("absent".into())),
        ),
        (
            "failed",
            None,
            Some("error"),
            4,
            Err(PresenceError::Failed("error".into())),
        ),
    ];
    for (result, method, detail, exit, expected) in cases {
        let line =
            serde_json::json!({"nonce":"child", "result":result, "method":method, "detail":detail})
                .to_string()
                + "\n";
        // When
        let outcome = parse_helper_output(line.as_bytes(), "child", Some(exit));
        // Then
        assert_eq!(outcome, expected);
    }
}

#[test]
fn parser_rejects_foreign_or_ambiguous_output() {
    // Given
    let valid = "{\"nonce\":\"child\",\"result\":\"ok\",\"method\":\"polkit\",\"detail\":null}\n";
    let cases = [
        (valid.into(), "foreign", Some(0)),
        (format!("{valid}{valid}"), "child", Some(0)),
        (format!("{valid}\n"), "child", Some(0)),
        ("not json\n".into(), "child", Some(0)),
        (valid.trim_end().into(), "child", Some(0)),
        (valid.into(), "child", Some(3)),
        (valid.into(), "child", None),
        (
            "{\"nonce\":\"child\",\"result\":\"denied\",\"method\":null,\"detail\":null}\n".into(),
            "child",
            Some(0),
        ),
        (
            "{\"nonce\":\"child\",\"result\":\"ok\",\"method\":null,\"detail\":null}\n".into(),
            "child",
            Some(0),
        ),
        (
            "{\"nonce\":\"child\",\"result\":\"ok\",\"method\":\"scripted\",\"detail\":null}\n"
                .into(),
            "child",
            Some(0),
        ),
        (
            "{\"nonce\":\"child\",\"result\":\"ok\",\"method\":\"remote_attested\",\"detail\":null}\n"
                .into(),
            "child",
            Some(0),
        ),
    ];
    for (line, nonce, exit) in cases {
        // When
        let outcome = parse_helper_output(line.as_bytes(), nonce, exit);
        // Then
        assert!(matches!(outcome, Err(PresenceError::Failed(_))));
    }
}

#[test]
fn encoder_roundtrips_every_os_outcome() {
    // Given
    let cases = [
        Ok(PresenceMethod::LocalAuthentication),
        Ok(PresenceMethod::WindowsHello),
        Ok(PresenceMethod::Polkit),
        Err(PresenceError::Denied),
        Err(PresenceError::Timeout),
        Err(PresenceError::Unavailable("no session".into())),
        Err(PresenceError::Failed("interrupted".into())),
    ];
    for expected in cases {
        // When
        let (line, exit) = encode_helper_result("unique", expected.clone()).unwrap();
        let outcome = parse_helper_output(line.as_bytes(), "unique", Some(i32::from(exit)));
        // Then
        assert_eq!(outcome, expected);
    }
}
