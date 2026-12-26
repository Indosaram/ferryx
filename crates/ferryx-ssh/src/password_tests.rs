use super::*;
fn host() -> SshHost {
    serde_json::from_value(serde_json::json!({"id":uuid::Uuid::new_v4().to_string(),"hostname":format!("{}.invalid",uuid::Uuid::new_v4()),"authMethod":"password"})).unwrap()
}

#[test]
fn credentials_are_transient_endpoint_scoped_and_redacted() {
    let host = host();
    let secret = "unique test password";
    assert_eq!(
        require(&host).unwrap_err().details.unwrap()["stage"],
        "authentication"
    );
    set(&host, Password::new(secret.into())).unwrap();
    let mut renamed = host.clone();
    renamed.id = "different-id".into();
    assert!(require(&renamed).is_ok());
    renamed.port = Some(2222);
    assert!(require(&renamed).is_err());
    let request = ferryx_daemon_client::daemon::protocol::DaemonRequest::SshPassword {
        host: host.clone(),
        password: Some(Password::new(secret.into())),
    };
    assert!(!format!("{request:?}").contains(secret));
    assert!(!serde_json::to_string(&host).unwrap().contains(secret));
    let plan = super::super::direct::ssh_plan(&host, "true".into(), false).unwrap();
    assert!(!format!("{plan:?}").contains(secret));
    let env = environment(&plan.args).unwrap();
    assert!(!format!("{env:?}").contains(secret));
    let port: u16 = env
        .iter()
        .find(|v| v.0 == "FERRYX_SSH_ASKPASS_PORT")
        .unwrap()
        .1
        .parse()
        .unwrap();
    let token = &env
        .iter()
        .find(|v| v.0 == "FERRYX_SSH_ASKPASS_TOKEN")
        .unwrap()
        .1;
    let mut stream = TcpStream::connect((std::net::Ipv4Addr::LOCALHOST, port)).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    stream.write_all(token.as_bytes()).unwrap();
    let mut received = String::new();
    stream.read_to_string(&mut received).unwrap();
    assert_eq!(received, secret);
    clear(&host).unwrap();
    assert!(require(&host).is_err());
}

#[test]
fn candidate_restores_saved_credential_when_probe_fails() {
    // Given: a saved endpoint credential with a stable broker capability.
    let host = host();
    set(&host, Password::new("saved".into())).unwrap();
    let saved = generation(&host).unwrap();
    // When: a candidate probe returns an authentication error.
    let result = (|| -> Result<(), IpcError> {
        let _candidate = push_candidate(&host, Password::new("wrong".into()))?;
        let candidate_generation = generation(&host)?.unwrap();
        assert_ne!(Some(candidate_generation.clone()), saved);
        // runtime::detect clears only the failed generation before returning.
        assert!(clear_generation(&host, &candidate_generation)?);
        Err(error("authentication failed"))
    })();
    // Then: the original password and capability are restored.
    assert!(result.is_err());
    assert_eq!(generation(&host).unwrap(), saved);
    assert_eq!(
        store()
            .lock()
            .unwrap()
            .get(&key(&host))
            .unwrap()
            .password
            .expose(),
        "saved"
    );
    clear(&host).unwrap();
}

#[test]
fn candidate_restores_saved_credential_when_probe_panics() {
    // Given: a saved credential before a probe starts.
    let host = host();
    set(&host, Password::new("saved".into())).unwrap();
    let saved = generation(&host).unwrap();
    // When: a probe unwinds after installing its candidate.
    let result = std::panic::catch_unwind(|| {
        let _candidate = push_candidate(&host, Password::new("candidate".into())).unwrap();
        panic!("probe panic");
    });
    // Then: unwinding restored the exact original capability.
    assert!(result.is_err());
    assert_eq!(generation(&host).unwrap(), saved);
    clear(&host).unwrap();
}

#[test]
fn candidate_restores_same_endpoint_when_duplicate_host_is_dropped() {
    // Given: two host IDs referring to the same endpoint.
    let host = host();
    set(&host, Password::new("saved".into())).unwrap();
    let saved = generation(&host).unwrap();
    let duplicate = SshHost {
        id: uuid::Uuid::new_v4().to_string(),
        ..host.clone()
    };
    // When: an add-host candidate is dropped without adoption.
    let candidate = push_candidate(&duplicate, Password::new("candidate".into())).unwrap();
    drop(candidate);
    // Then: the endpoint's saved credential remains usable.
    assert_eq!(generation(&host).unwrap(), saved);
    assert_eq!(
        store()
            .lock()
            .unwrap()
            .get(&key(&host))
            .unwrap()
            .password
            .expose(),
        "saved"
    );
    clear(&host).unwrap();
}

#[tokio::test]
async fn candidate_restores_saved_credential_when_probe_is_cancelled() {
    // Given: a saved endpoint and a probe that signals after installing its candidate.
    let host = host();
    set(&host, Password::new("saved".into())).unwrap();
    let saved = generation(&host).unwrap();
    let probe_host = host.clone();
    let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
    let probe = tokio::spawn(async move {
        let _candidate = push_candidate(&probe_host, Password::new("candidate".into())).unwrap();
        ready_tx.send(()).unwrap();
        std::future::pending::<()>().await;
    });
    tokio::time::timeout(Duration::from_secs(5), ready_rx)
        .await
        .unwrap()
        .unwrap();
    // When: cancellation drops the suspended probe future.
    probe.abort();
    assert!(tokio::time::timeout(Duration::from_secs(5), probe)
        .await
        .unwrap()
        .unwrap_err()
        .is_cancelled());
    // Then: its RAII guard has restored the saved capability.
    assert_eq!(generation(&host).unwrap(), saved);
    clear(&host).unwrap();
}

#[test]
fn candidate_is_removed_when_no_saved_credential_exists() {
    // Given: an endpoint with no stored credential.
    let host = host();
    // When: a successful candidate is released and explicitly adopted.
    let candidate = push_candidate(&host, Password::new("candidate".into())).unwrap();
    drop(candidate);
    // Then: probing alone did not persist a password; explicit set can adopt it.
    assert_eq!(generation(&host).unwrap(), None);
    set(&host, Password::new("candidate".into())).unwrap();
    assert!(require(&host).is_ok());
    clear(&host).unwrap();
}

#[test]
fn invalid_candidate_leaves_saved_credential_unchanged() {
    // Given: an existing saved endpoint credential.
    let host = host();
    set(&host, Password::new("saved".into())).unwrap();
    let saved = generation(&host).unwrap();
    // When: invalid candidates cross the password boundary.
    for value in [
        "".to_owned(),
        "line\nbreak".into(),
        "carriage\rreturn".into(),
        "nul\0byte".into(),
        "x".repeat(4097),
    ] {
        assert!(push_candidate(&host, Password::new(value)).is_err());
    }
    // Then: no invalid candidate replaced the saved capability.
    assert_eq!(generation(&host).unwrap(), saved);
    clear(&host).unwrap();
}

#[test]
fn stale_generation_cannot_clear_replacement() {
    let host = host();
    set(&host, Password::new("first".into())).unwrap();
    let old = generation(&host).unwrap().unwrap();
    set(&host, Password::new("second".into())).unwrap();
    assert!(!clear_generation(&host, &old).unwrap());
    assert!(require(&host).is_ok());
    assert!(clear_generation(&host, &generation(&host).unwrap().unwrap()).unwrap());
    assert!(require(&host).is_err());
}

#[test]
fn a_jump_host_with_padded_parts_stores_the_key_the_lookup_will_build() {
    // `jump_target` trims every comma-separated part before `-J` reaches ssh, and the askpass
    // lookup keys on that same argv value. The credential key must match it exactly or the
    // password is stored under a name the lookup can never produce.
    let mut host = host();
    host.jump_host = Some(" bastion1 , bastion2 ".into());
    set(&host, Password::new("secret".into())).unwrap();

    let argv = crate::exec::jump_target(&host)
        .expect("a valid jump host is accepted")
        .expect("the jump host is set");
    assert_eq!(argv, "bastion1,bastion2", "each part is trimmed");
    assert_eq!(
        key(&host),
        format!("{}|{}", host.key(), argv),
        "the stored key is exactly the key the lookups derive from the argv"
    );
}

#[test]
fn argument_endpoint_lookup_matches_explicit_default_user_ipv6_and_jump() {
    for (hostname, username, port, jump) in [
        ("ssh-alias", None, None, None),
        ("2001:db8::1", Some("user"), Some(2222), None),
        (
            "destination",
            Some("user"),
            Some(22),
            Some("jump@bastion:2200"),
        ),
    ] {
        let mut host = host();
        host.hostname = hostname.into();
        host.username = username.map(Into::into);
        host.port = port;
        host.jump_host = jump.map(Into::into);
        set(&host, Password::new("endpoint-test".into())).unwrap();
        let plan = super::super::direct::ssh_plan(&host, "true".into(), false).unwrap();
        assert!(environment(&plan.args).is_ok());
        clear(&host).unwrap();
    }
}

#[test]
fn invalid_passwords_do_not_enter_store() {
    let host = host();
    for value in ["", "line\nbreak", "nul\0byte"] {
        assert!(set(&host, Password::new(value.into())).is_err());
    }
    assert!(require(&host).is_err());
}

#[test]
fn askpass_prompt_argument_detection() {
    assert!(is_askpass_prompt_args(&["ferryx-cli", "Password:"]));
    assert!(is_askpass_prompt_args(&[
        "ferryx",
        "user@example.test's password: "
    ]));
    assert!(!is_askpass_prompt_args(&["ferryx-cli"]));
    assert!(!is_askpass_prompt_args(&["ferryx-cli", "--daemon"]));
    assert!(!is_askpass_prompt_args(&["ferryx-cli", "open", "file.txt"]));
    assert!(!is_askpass_prompt_args(&[
        "ferryx-cli",
        "remote",
        "pair",
        "123456"
    ]));
}

#[test]
fn askpass_dispatch_returns_none_for_non_prompt_invocations() {
    // Ordinary CLI and daemon launches without askpass prompt or port environment return None
    assert_eq!(run_askpass_with(None, None, false), None);
    // Even if prompt is given without askpass port, returns None (and reports diagnostic)
    assert_eq!(run_askpass_with(None, None, true), None);
}

#[test]
fn askpass_dispatch_serves_password_when_credentials_match() {
    use std::io::Read;
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind listener");
    let port = listener.local_addr().unwrap().port();
    let expected_token = "secret-broker-token-1234";
    let expected_password = "correct-horse-battery-staple";

    let server = std::thread::spawn(move || {
        let (mut socket, _) = listener.accept().expect("accept connection");
        let mut buf = vec![0u8; expected_token.len()];
        socket.read_exact(&mut buf).expect("read token");
        assert_eq!(std::str::from_utf8(&buf).unwrap(), expected_token);
        use std::io::Write;
        socket
            .write_all(expected_password.as_bytes())
            .expect("write password");
    });

    let code = run_askpass_with(
        Some(port.to_string()),
        Some(expected_token.to_string()),
        true,
    );
    server.join().expect("server thread finished");
    assert_eq!(
        code,
        Some(0),
        "run_askpass must return 0 on successful credential exchange"
    );
}

