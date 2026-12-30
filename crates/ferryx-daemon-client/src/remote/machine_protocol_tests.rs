use super::*;
use serde_json::{json, Value};

// Both runtimes read the same full-wire cases; no Rust-only field mutation.
fn parity_decode(kind: &str, value: &Value) -> Result<Value, DecodeError> {
    let bytes = serde_json::to_vec(value).unwrap();
    fn parse<T: serde::de::DeserializeOwned + Serialize>(
        bytes: &[u8],
        limit: usize,
    ) -> Result<Value, DecodeError> {
        Ok(serde_json::to_value(decode_json::<T>(bytes, limit)?)?)
    }
    match kind {
        "target" => parse::<RunTarget>(&bytes, MACHINE_JSON_MAX_BYTES),
        "pairedProject" => parse::<PairedProject>(&bytes, MACHINE_JSON_MAX_BYTES),
        "descriptor" => parse::<ProxyDescriptor>(&bytes, MACHINE_JSON_MAX_BYTES),
        "capabilities" => parse::<Capabilities>(&bytes, MACHINE_JSON_MAX_BYTES),
        "directories" => parse::<Directories>(&bytes, DIRECTORY_JSON_MAX_BYTES),
        "project" => parse::<Project>(&bytes, MACHINE_JSON_MAX_BYTES),
        "projects" => parse::<Projects>(&bytes, MACHINE_JSON_MAX_BYTES),
        "worktree" => parse::<Worktree>(&bytes, MACHINE_JSON_MAX_BYTES),
        "worktrees" => parse::<Worktrees>(&bytes, MACHINE_JSON_MAX_BYTES),
        "session" => parse::<Session>(&bytes, MACHINE_JSON_MAX_BYTES),
        "sessions" => parse::<Sessions>(&bytes, MACHINE_JSON_MAX_BYTES),
        "error" => parse::<ErrorEnvelope>(&bytes, MACHINE_JSON_MAX_BYTES),
        "attached" => parse::<Attached>(&bytes, CONTROL_JSON_MAX_BYTES),
        "worktreeStatus" => parse::<WorktreeStatus>(&bytes, MACHINE_JSON_MAX_BYTES),
        "sessionDetail" => parse::<SessionDetail>(&bytes, MACHINE_JSON_MAX_BYTES),
        "operation" => parse::<Operation>(&bytes, MACHINE_JSON_MAX_BYTES),
        "control" => parse::<Control>(&bytes, CONTROL_JSON_MAX_BYTES),
        "registerRequest" => parse::<RegisterRequest>(&bytes, MACHINE_JSON_MAX_BYTES),
        "unregisterRequest" => parse::<UnregisterRequest>(&bytes, MACHINE_JSON_MAX_BYTES),
        "createWorktreeRequest" => parse::<CreateWorktreeRequest>(&bytes, MACHINE_JSON_MAX_BYTES),
        "deleteWorktreeRequest" => parse::<DeleteWorktreeRequest>(&bytes, MACHINE_JSON_MAX_BYTES),
        "createSessionRequest" => parse::<CreateSessionRequest>(&bytes, MACHINE_JSON_MAX_BYTES),
        "closeSessionRequest" => parse::<CloseSessionRequest>(&bytes, MACHINE_JSON_MAX_BYTES),
        kind => panic!("uncovered parity kind {kind}"),
    }
}

#[test]
fn legacy_valid_ssh_targets_roundtrip_without_normalization() {
    for host in ["ssh-a", "saved-host-123", " host-with-padding "] {
        let value = json!({"kind":"ssh", "hostId":host});
        let parsed: RunTarget = serde_json::from_value(value.clone()).unwrap();
        assert_eq!(
            parsed,
            RunTarget::Ssh {
                host_id: host.into()
            }
        );
        assert_eq!(serde_json::to_value(parsed).unwrap(), value);
    }
    for host in ["", " \t"] {
        assert!(serde_json::from_value::<RunTarget>(json!({"kind":"ssh", "hostId":host})).is_err());
    }
}

#[test]
fn expanded_shared_parity_fixtures() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../docs/evidence/paired-daemon/fixtures");
    let valid: Vec<Value> =
        serde_json::from_slice(&std::fs::read(root.join("parity-valid.json")).unwrap()).unwrap();
    for fixture in valid {
        let kind = fixture["kind"].as_str().unwrap();
        assert_eq!(
            parity_decode(kind, &fixture["value"]).unwrap(),
            fixture["value"],
            "valid {kind}"
        );
    }
    let invalid: Vec<Value> =
        serde_json::from_slice(&std::fs::read(root.join("parity-invalid.json")).unwrap()).unwrap();
    let mut accepted = Vec::new();
    for fixture in invalid {
        if parity_decode(fixture["kind"].as_str().unwrap(), &fixture["value"]).is_ok() {
            accepted.push(fixture["name"].clone());
        }
    }
    for case in &accepted {
        println!("ACCEPTED_INVALID {case}");
    }
    assert!(
        accepted.is_empty(),
        "accepted {} invalid full-wire fixtures; see individual ACCEPTED_INVALID lines",
        accepted.len()
    );
}

fn roundtrip<T: serde::de::DeserializeOwned + Serialize>(value: &Value, limit: usize) {
    let wire = serde_json::to_vec(value).unwrap();
    let parsed: T = decode_json(&wire, limit).unwrap();
    assert_eq!(serde_json::to_value(parsed).unwrap(), *value);
}

#[test]
fn shared_fixtures_roundtrip_through_public_decoder() {
    let fixtures: Vec<Value> = serde_json::from_str(include_str!(
        "../../../../docs/evidence/paired-daemon/fixtures/contracts.json"
    ))
    .unwrap();
    for fixture in fixtures {
        let value = &fixture["value"];
        match fixture["kind"].as_str().unwrap() {
            "capabilities" => roundtrip::<Capabilities>(value, MACHINE_JSON_MAX_BYTES),
            "directories" => roundtrip::<Directories>(value, DIRECTORY_JSON_MAX_BYTES),
            "project" => roundtrip::<Project>(value, MACHINE_JSON_MAX_BYTES),
            "projects" => roundtrip::<Projects>(value, MACHINE_JSON_MAX_BYTES),
            "worktree" => roundtrip::<Worktree>(value, MACHINE_JSON_MAX_BYTES),
            "worktrees" => roundtrip::<Worktrees>(value, MACHINE_JSON_MAX_BYTES),
            "session" => roundtrip::<Session>(value, MACHINE_JSON_MAX_BYTES),
            "sessions" => roundtrip::<Sessions>(value, MACHINE_JSON_MAX_BYTES),
            "error" => roundtrip::<ErrorEnvelope>(value, MACHINE_JSON_MAX_BYTES),
            "attached" => roundtrip::<Attached>(value, CONTROL_JSON_MAX_BYTES),
            kind => panic!("uncovered fixture {kind}"),
        }
    }
}

#[test]
fn session_labels_are_optional_and_roundtrip() {
    let legacy = json!({
        "target": {"machineId": "m", "daemonEpoch": "7", "sessionId": "s"},
        "workspaceId": "w", "worktree": null, "cwd": "/repo", "cols": 80, "rows": 24,
        "running": true, "providerSession": null, "startSequence": "0", "endSequence": "0"
    });
    let parsed: Session = decode_json(
        &serde_json::to_vec(&legacy).unwrap(),
        MACHINE_JSON_MAX_BYTES,
    )
    .expect("a row from an older host still decodes");
    assert_eq!(parsed.thread_title, None);
    assert_eq!(parsed.foreground, None);
    assert_eq!(parsed.launch_provider_session, None);
    assert_eq!(parsed.role_pane, None, "an older host names no role pane");
    assert_eq!(serde_json::to_value(&parsed).unwrap(), legacy);

    let mut labelled = legacy.clone();
    labelled["rolePane"] = json!({"role": "supervisor"});
    labelled["threadTitle"] = json!("fix the login bug");
    labelled["foreground"] = json!({"name": "bun dev", "shell": false});
    labelled["launchProviderSession"] = json!({"key": "session_id", "id": "started-with"});
    let parsed: Session = decode_json(
        &serde_json::to_vec(&labelled).unwrap(),
        MACHINE_JSON_MAX_BYTES,
    )
    .unwrap();
    assert_eq!(parsed.thread_title.as_deref(), Some("fix the login bug"));
    assert_eq!(
        parsed.role_pane,
        Some(ferryx_agent_control_proto::RolePane {
            role: ferryx_agent_control_proto::LaunchRole::Supervisor,
            name: None,
        })
    );
    assert_eq!(
        parsed.foreground,
        Some(ForegroundProgram {
            name: "bun dev".into(),
            shell: false
        })
    );
    assert_eq!(serde_json::to_value(&parsed).unwrap(), labelled);
}

#[test]
fn identity_is_host_qualified_and_preserves_large_epoch() {
    let a = RemoteTerminalTarget {
        machine_id: "machine".into(),
        daemon_epoch: Epoch(9007199254740993),
        session_id: "pty-1".into(),
    };
    assert_ne!(
        desktop_workspace_id("a", "project").unwrap(),
        desktop_workspace_id("b", "project").unwrap()
    );
    assert_ne!(
        proxy_backend_id("a", &a).unwrap(),
        proxy_backend_id("b", &a).unwrap()
    );
    assert_eq!(
        serde_json::to_value(&a).unwrap()["daemonEpoch"],
        "9007199254740993"
    );
    assert_ne!(
        desktop_workspace_id("a\",\"b", "c").unwrap(),
        desktop_workspace_id("a", "b\",\"c").unwrap()
    );
}

#[test]
fn lifecycle_and_descriptor_fixtures_roundtrip() {
    let fixtures: Vec<Value> = serde_json::from_str(include_str!(
        "../../../../docs/evidence/paired-daemon/fixtures/lifecycle.json"
    ))
    .unwrap();
    for fixture in fixtures {
        let v = &fixture["value"];
        match fixture["kind"].as_str().unwrap() {
            "worktreeStatus" => roundtrip::<WorktreeStatus>(v, MACHINE_JSON_MAX_BYTES),
            "sessionDetail" => roundtrip::<SessionDetail>(v, MACHINE_JSON_MAX_BYTES),
            "operation" => roundtrip::<Operation>(v, MACHINE_JSON_MAX_BYTES),
            "control" => roundtrip::<Control>(v, CONTROL_JSON_MAX_BYTES),
            "registerRequest" => roundtrip::<RegisterRequest>(v, MACHINE_JSON_MAX_BYTES),
            "unregisterRequest" => roundtrip::<UnregisterRequest>(v, MACHINE_JSON_MAX_BYTES),
            "createWorktreeRequest" => {
                roundtrip::<CreateWorktreeRequest>(v, MACHINE_JSON_MAX_BYTES)
            }
            "deleteWorktreeRequest" => {
                roundtrip::<DeleteWorktreeRequest>(v, MACHINE_JSON_MAX_BYTES)
            }
            "createSessionRequest" => roundtrip::<CreateSessionRequest>(v, MACHINE_JSON_MAX_BYTES),
            "closeSessionRequest" => roundtrip::<CloseSessionRequest>(v, MACHINE_JSON_MAX_BYTES),
            kind => panic!("uncovered fixture {kind}"),
        }
    }
    let descriptor: Value = serde_json::from_str(include_str!(
        "../../../../docs/evidence/paired-daemon/fixtures/descriptor.json"
    ))
    .unwrap();
    roundtrip::<ProxyDescriptor>(&descriptor, MACHINE_JSON_MAX_BYTES);
    let parsed: ProxyDescriptor = serde_json::from_value(descriptor).unwrap();
    assert_eq!(parsed.remote_target.daemon_epoch, Epoch(9007199254740993));
    assert_eq!(parsed.remote_cursor, Epoch(9007199254740995));
    assert_eq!(parsed.native_attachment.daemon_epoch, Epoch(17));
    assert_eq!(parsed.native_attachment.last_output_sequence, Epoch(23));
    println!("SURFACE {}", serde_json::to_string(&parsed).unwrap());
}

#[test]
fn known_answer_full_hashes_match_shared_fixtures() {
    let fixtures: Vec<Value> = serde_json::from_str(include_str!(
        "../../../../docs/evidence/paired-daemon/fixtures/identities.json"
    ))
    .unwrap();
    for v in fixtures {
        let target: RemoteTerminalTarget = serde_json::from_value(v["target"].clone()).unwrap();
        assert_eq!(
            desktop_workspace_id(
                v["hostId"].as_str().unwrap(),
                v["remoteWorkspaceId"].as_str().unwrap()
            )
            .unwrap(),
            v["workspaceId"]
        );
        assert_eq!(
            proxy_backend_id(v["hostId"].as_str().unwrap(), &target).unwrap(),
            v["localProxyId"]
        );
    }
}

#[test]
fn shared_invalid_fixtures_are_rejected() {
    let valid: Vec<Value> = serde_json::from_str(include_str!(
        "../../../../docs/evidence/paired-daemon/fixtures/contracts.json"
    ))
    .unwrap();
    let invalid: Vec<Value> = serde_json::from_str(include_str!(
        "../../../../docs/evidence/paired-daemon/fixtures/invalid.json"
    ))
    .unwrap();
    let mut accepted = Vec::new();
    for case in invalid {
        let mut value = valid
            .iter()
            .find(|base| base["kind"] == case["kind"])
            .unwrap()["value"]
            .clone();
        let field = case["field"].as_str().unwrap();
        if case["omit"] == true {
            value.as_object_mut().unwrap().remove(field);
        } else {
            value[field] = case["value"].clone();
        }
        let bytes = serde_json::to_vec(&value).unwrap();
        let rejected = match case["kind"].as_str().unwrap() {
            "session" => decode_json::<Session>(&bytes, MACHINE_JSON_MAX_BYTES).is_err(),
            "attached" => decode_json::<Attached>(&bytes, CONTROL_JSON_MAX_BYTES).is_err(),
            "capabilities" => decode_json::<Capabilities>(&bytes, MACHINE_JSON_MAX_BYTES).is_err(),
            "project" => decode_json::<Project>(&bytes, MACHINE_JSON_MAX_BYTES).is_err(),
            "worktree" => decode_json::<Worktree>(&bytes, MACHINE_JSON_MAX_BYTES).is_err(),
            "directories" => decode_json::<Directories>(&bytes, DIRECTORY_JSON_MAX_BYTES).is_err(),
            kind => panic!("uncovered invalid fixture {kind}"),
        };
        if !rejected {
            accepted.push(case["name"].clone());
        }
    }
    assert!(
        accepted.is_empty(),
        "accepted invalid fixtures: {accepted:?}"
    );
}

#[test]
fn missing_metadata_and_unknown_targets_never_become_local() {
    let id = desktop_workspace_id("a", "project").unwrap();
    let valid = json!({"workspaceId":id,"repoRoot":"/app","target":{"kind":"pairedDaemon","hostId":"a"},"remoteWorkspaceId":"project"});
    roundtrip::<PairedProject>(&valid, MACHINE_JSON_MAX_BYTES);
    for field in ["target", "remoteWorkspaceId"] {
        let mut bad = valid.clone();
        bad.as_object_mut().unwrap().remove(field);
        assert!(serde_json::from_value::<PairedProject>(bad).is_err());
    }
    for target in [
        json!({"kind":"pairedDaemon"}),
        json!({"kind":"future"}),
        json!({"kind":"pairedDaemon","hostId":" "}),
    ] {
        assert!(serde_json::from_value::<RunTarget>(target).is_err());
    }
}

#[test]
fn malformed_epochs_and_oversized_json_are_rejected() {
    for epoch in [
        json!(9007199254740993_u64),
        json!("01"),
        json!("+1"),
        json!("-1"),
        json!("1.0"),
        json!("18446744073709551616"),
        json!(" 1"),
        json!(""),
    ] {
        assert!(serde_json::from_value::<RemoteTerminalTarget>(
            json!({"machineId":"m","daemonEpoch":epoch,"sessionId":"s"})
        )
        .is_err());
    }
    let bytes = vec![b' '; MACHINE_JSON_MAX_BYTES + 1];
    assert!(matches!(
        decode_json::<Project>(&bytes, MACHINE_JSON_MAX_BYTES),
        Err(DecodeError::PayloadTooLarge)
    ));
}

#[test]
fn published_origins_are_optional_on_the_wire_and_omitted_when_empty() {
    // A host that publishes nothing - loopback-only, or an older build - keeps the exact wire
    // shape it had before this field existed: no key on the way out, empty list on the way in.
    let legacy = json!({
        "apiVersion": 1,
        "machineId": "machine-a",
        "daemonEpoch": "9007199254740993",
        "platform": "linux",
        "accessScope": "machine",
        "permission": "control",
        "capabilities": ["terminalStreamV1"],
        "limits": {"directoryEntries": 1000, "terminalSessions": 64}
    });
    let parsed: Capabilities = decode_json(
        &serde_json::to_vec(&legacy).unwrap(),
        MACHINE_JSON_MAX_BYTES,
    )
    .unwrap();
    assert_eq!(parsed.schema_fingerprint, None);
    assert_eq!(parsed.schema_major, None);
    assert_eq!(parsed.schema_gate(), SchemaGate::default());
    assert!(
        parsed.published_origins.is_empty(),
        "an absent list must decode as no hints, not as a failure"
    );
    assert_eq!(
        serde_json::to_value(&parsed).unwrap(),
        legacy,
        "a host with no hints must not grow a new key on the wire"
    );

    // A publishing host adds the list, and observedAt survives the trip unchanged: it is the
    // ordering key a client uses to prefer the freshest record, so it cannot be rounded.
    let mut publishing = legacy.clone();
    publishing["publishedOrigins"] = json!([
        {"kind": "tailscale", "origin": "http://100.101.102.103:43821", "observedAt": 1794530854000_u64}
    ]);
    roundtrip::<Capabilities>(&publishing, MACHINE_JSON_MAX_BYTES);
}

#[test]
fn capabilities_schema_fields_roundtrip_and_project_to_schema_gate() {
    // Given a peer advertising schema metadata on the capabilities response.
    let wire = json!({
        "apiVersion": 1,
        "machineId": "machine-a",
        "daemonEpoch": "1",
        "platform": "linux",
        "accessScope": "machine",
        "permission": "control",
        "capabilities": ["terminalStreamV1"],
        "limits": {"directoryEntries": 1000, "terminalSessions": 64},
        "schemaFingerprint": "peer-schema-fingerprint",
        "schemaMajor": 7
    });

    // When the capabilities response is decoded.
    let parsed: Capabilities =
        decode_json(&serde_json::to_vec(&wire).unwrap(), MACHINE_JSON_MAX_BYTES).unwrap();

    // Then both fields survive serialization and are available to schema negotiation.
    assert_eq!(serde_json::to_value(&parsed).unwrap(), wire);
    assert_eq!(
        parsed.schema_gate(),
        SchemaGate {
            schema_fingerprint: Some("peer-schema-fingerprint".into()),
            schema_major: Some(7),
        }
    );
}

#[test]
fn request_ids_must_be_bare_hyphenated_uuids_on_the_host_wire() {
    let uuid = "2f9a1c3e-4b5d-4e6f-8a90-1b2c3d4e5f60";
    assert!(is_hyphenated_uuid(uuid));
    for bad in [
        format!("shell-replacement-{uuid}"),
        format!("restart-session-1-{uuid}"),
        uuid.replace('-', ""),
        format!("{uuid} "),
        String::new(),
    ] {
        assert!(
            !is_hyphenated_uuid(&bad),
            "{bad} must not pass the wire contract"
        );
    }
}

#[test]
fn host_request_id_rewrites_only_non_conforming_ids() {
    let uuid = "2f9a1c3e-4b5d-4e6f-8a90-1b2c3d4e5f60";
    assert_eq!(
        host_request_id(uuid),
        uuid,
        "conforming ids pass through unchanged"
    );
    let prefixed = format!("shell-replacement-{uuid}");
    let rewritten = host_request_id(&prefixed);
    assert_ne!(rewritten, prefixed);
    assert!(is_hyphenated_uuid(&rewritten));
    assert_ne!(
        host_request_id(""),
        host_request_id(""),
        "fresh ids stay unique"
    );
}

#[test]
fn create_session_request_rejects_prefixed_request_ids() {
    let uuid = "2f9a1c3e-4b5d-4e6f-8a90-1b2c3d4e5f60";
    let wire = |request_id: String| {
        json!({
            "requestId": request_id,
            "workspaceId": "ws",
            "worktree": null,
            "cols": 80,
            "rows": 24,
            "inheritFromSessionId": null,
            "cwdRelative": null,
            "startup": {"kind": "shell"}
        })
    };
    assert!(serde_json::from_value::<CreateSessionRequest>(wire(uuid.to_string())).is_ok());
    assert!(
        serde_json::from_value::<CreateSessionRequest>(wire(format!("shell-replacement-{uuid}")))
            .is_err(),
        "the host validator rejects prefixed ids; submits must normalize first"
    );
    let normalized = host_request_id(&format!("restart-s1-{uuid}"));
    assert!(serde_json::from_value::<CreateSessionRequest>(wire(normalized)).is_ok());
}

#[test]
fn agent_continue_roundtrips_and_refuses_unknown_keys_and_client_argv() {
    let value = json!({
        "kind": "agentContinue",
        "agentType": "claude",
        "providerSession": {"key": "session_id", "id": "sess-1"},
        "mode": "fork"
    });
    let parsed: Startup = serde_json::from_value(value.clone()).expect("continue startup");
    assert_eq!(serde_json::to_value(&parsed).unwrap(), value);
    assert!(validate_create_startup(&value).is_ok());
    for extra in ["argv", "args", "command"] {
        let mut bad = value.clone();
        bad[extra] = json!(["--dangerously-skip-permissions"]);
        assert_eq!(
            validate_create_startup(&bad),
            Err("INVALID_REQUEST"),
            "{extra}"
        );
    }
    // A paired desktop keeps the launcher in the startup it forwards, so an `mhc` pane resumes
    // through `mhc` on the host.
    let resume = json!({
        "kind": "agentResume",
        "agentType": "maho",
        "providerSession": {"key": "session_id", "id": "sess-1", "launcher": "mhc"}
    });
    let mut continued = value.clone();
    continued["agentType"] = json!("maho");
    continued["providerSession"]["launcher"] = json!("mhc");
    for launched in [resume, continued] {
        assert_eq!(validate_create_startup(&launched), Ok(()), "{launched}");
        let parsed: Startup = serde_json::from_value(launched.clone()).expect("launcher startup");
        assert_eq!(serde_json::to_value(&parsed).unwrap(), launched);
    }
    let mut nested = value.clone();
    nested["providerSession"]["transcriptPath"] = json!("/tmp/secret");
    assert_eq!(validate_create_startup(&nested), Err("INVALID_REQUEST"));
    let mut mode = value.clone();
    mode["mode"] = json!("detach");
    assert_eq!(validate_create_startup(&mode), Err("INVALID_REQUEST"));
    assert!(serde_json::from_value::<Startup>(mode).is_err());
}

/// The shared fixture's session row, written before `continuity` existed.
fn continuity_free_session() -> Value {
    let fixtures: Vec<Value> = serde_json::from_str(include_str!(
        "../../../../docs/evidence/paired-daemon/fixtures/contracts.json"
    ))
    .unwrap();
    fixtures
        .into_iter()
        .find(|fixture| fixture["kind"] == "session")
        .expect("session fixture")["value"]
        .clone()
}

#[test]
fn session_continuity_is_optional_and_roundtrips() {
    let older = continuity_free_session();
    let parsed: Session = serde_json::from_value(older.clone()).expect("older host row");
    assert_eq!(parsed.continuity, None);
    assert_eq!(serde_json::to_value(&parsed).unwrap(), older);

    for continuity in [
        json!({"state": "none", "owned": false}),
        json!({"state": "restoring", "owned": true}),
        json!({"state": "restored", "owned": true, "recoveredFrom": "old"}),
        json!({"state": "interrupted", "owned": false, "reason": "notSaved"}),
        json!({"state": "failed", "owned": true}),
    ] {
        let mut row = continuity_free_session();
        row["continuity"] = continuity;
        roundtrip::<Session>(&row, MACHINE_JSON_MAX_BYTES);
    }
}

#[test]
fn malformed_continuity_is_treated_as_absent() {
    use crate::daemon::protocol::{DaemonSessionDetails, SessionSummaryEntry};

    for continuity in [
        json!("restored"),
        json!({"owned": true}),
        json!({"state": "restored"}),
        json!({"state": "resurrected", "owned": true}),
        json!({"state": "restored", "owned": "yes"}),
    ] {
        let mut row = continuity_free_session();
        row["continuity"] = continuity.clone();
        let wire = serde_json::to_vec(&row).unwrap();
        let parsed: Session = decode_json(&wire, MACHINE_JSON_MAX_BYTES).expect("the row survives");
        assert_eq!(parsed.continuity, None, "{continuity}");
        assert_eq!(
            serde_json::to_value(&parsed).unwrap(),
            continuity_free_session()
        );

        let details: DaemonSessionDetails = serde_json::from_value(json!({
            "sessionId": "s", "workspaceId": null, "worktree": null, "cwd": null,
            "cols": 80, "rows": 24, "running": true, "startSequence": null, "endSequence": null,
            "continuity": continuity.clone()
        }))
        .expect("the details survive");
        assert_eq!(details.continuity, None, "{continuity}");

        let summary: SessionSummaryEntry = serde_json::from_value(json!({
            "sessionId": "s", "cwd": null, "running": true, "daemonEpoch": null,
            "incarnation": null, "continuity": continuity.clone()
        }))
        .expect("the summary survives");
        assert_eq!(summary.continuity, None, "{continuity}");
    }
}

#[test]
fn details_and_summaries_carry_continuity_only_when_present() {
    use crate::daemon::protocol::{
        DaemonSessionDetails, PaneContinuity, PaneContinuityState, SessionSummaryEntry,
    };

    let continuity = PaneContinuity {
        state: PaneContinuityState::Restored,
        owned: true,
        recovered_from: Some("old".into()),
        reason: None,
        awaits_tab_in: None,
        unclaimed: false,
        background: false,
        may_return: None,
    };

    let older = json!({
        "sessionId": "s", "workspaceId": null, "worktree": null, "cwd": null,
        "cols": 80, "rows": 24, "running": true, "startSequence": null, "endSequence": null
    });
    let mut details: DaemonSessionDetails = serde_json::from_value(older).unwrap();
    assert_eq!(details.continuity, None);
    assert!(serde_json::to_value(&details)
        .unwrap()
        .get("continuity")
        .is_none());
    details.continuity = Some(continuity.clone());
    let wire = serde_json::to_value(&details).unwrap();
    assert_eq!(
        wire["continuity"],
        json!({"state": "restored", "owned": true, "recoveredFrom": "old"})
    );
    assert_eq!(
        serde_json::from_value::<DaemonSessionDetails>(wire).unwrap(),
        details
    );

    let older = json!({
        "sessionId": "s", "cwd": null, "running": true, "daemonEpoch": null, "incarnation": null
    });
    let mut summary: SessionSummaryEntry = serde_json::from_value(older.clone()).unwrap();
    assert_eq!(summary.continuity, None);
    assert_eq!(serde_json::to_value(&summary).unwrap(), older);
    summary.continuity = Some(continuity);
    let wire = serde_json::to_value(&summary).unwrap();
    assert_eq!(
        serde_json::from_value::<SessionSummaryEntry>(wire).unwrap(),
        summary
    );
}

#[test]
fn pane_continuity_retry_request_and_replacement_details_wire_shape() {
    use crate::daemon::protocol::{
        DaemonRequest, ReplacementSessionDetails, PANE_CONTINUITY_CAPABILITY,
    };

    assert_eq!(PANE_CONTINUITY_CAPABILITY, "paneContinuityV1");
    let wire = json!({"type": "retryPaneRestore", "sessionId": "s"});
    let request: DaemonRequest = serde_json::from_value(wire.clone()).unwrap();
    assert!(matches!(
        &request,
        DaemonRequest::RetryPaneRestore { session_id } if session_id == "s"
    ));
    assert_eq!(serde_json::to_value(&request).unwrap(), wire);

    let details = ReplacementSessionDetails {
        replacement_session_id: "new".into(),
    };
    assert_eq!(
        serde_json::to_value(details).unwrap(),
        json!({"replacementSessionId": "new"})
    );
}
