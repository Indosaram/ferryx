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
    assert_eq!(serde_json::to_value(&parsed).unwrap(), legacy);

    let mut labelled = legacy.clone();
    labelled["threadTitle"] = json!("fix the login bug");
    labelled["foreground"] = json!({"name": "bun dev", "shell": false});
    let parsed: Session = decode_json(
        &serde_json::to_vec(&labelled).unwrap(),
        MACHINE_JSON_MAX_BYTES,
    )
    .unwrap();
    assert_eq!(parsed.thread_title.as_deref(), Some("fix the login bug"));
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

const TM_WIRE_GOLDEN: &str = include_str!("../../../../src-tauri/src/remote/fixtures/tm_wire_golden.json");

fn tm_golden() -> Value {
    serde_json::from_str(TM_WIRE_GOLDEN).expect("the golden wire fixture is JSON")
}

/// Decodes `value` as `T` and requires the re-encoded form to be byte-for-byte the same JSON.
fn assert_golden_round_trip<T: serde::de::DeserializeOwned + Serialize>(value: &Value) -> T {
    let decoded: T = serde_json::from_value(value.clone())
        .unwrap_or_else(|error| panic!("golden value must decode: {error}: {value}"));
    assert_eq!(serde_json::to_value(&decoded).unwrap(), *value);
    decoded
}

#[test]
fn tm_golden_wire_fixture_round_trips_and_omits_unset_optional_fields() {
    let golden = tm_golden();
    assert_eq!(golden["schemaMajor"], json!(SCHEMA_MAJOR));
    assert_eq!(
        golden["capabilities"],
        json!(crate::daemon::protocol::TEAM_MACHINE_CAPABILITIES),
        "the capability strings are frozen"
    );

    // An older reporter's frame decodes with the new fields absent and re-encodes unchanged.
    let legacy: crate::daemon::protocol::AgentStateReport =
        assert_golden_round_trip(&golden["agentStateReport"]["legacy"]);
    assert_eq!(
        (
            legacy.files,
            legacy.last_action,
            legacy.degraded_policy_reason
        ),
        (None, None, None)
    );
    let full: crate::daemon::protocol::AgentStateReport =
        assert_golden_round_trip(&golden["agentStateReport"]["full"]);
    assert_eq!(full.files.as_deref().map(<[String]>::len), Some(2));

    let write: crate::remote::protocol::ClientControlMessage =
        assert_golden_round_trip(&golden["remoteWrite"]["legacy"]);
    assert!(matches!(
        write,
        crate::remote::protocol::ClientControlMessage::RemoteWrite {
            input_seq: None,
            payload_sha256: None,
            ..
        }
    ));
    let write: crate::remote::protocol::ClientControlMessage =
        assert_golden_round_trip(&golden["remoteWrite"]["sequenced"]);
    assert!(matches!(
        write,
        crate::remote::protocol::ClientControlMessage::RemoteWrite {
            input_epoch: Some(2),
            input_seq: Some(9),
            ..
        }
    ));
    let ack: crate::remote::protocol::ServerControlMessage =
        assert_golden_round_trip(&golden["inputAck"]);
    assert!(matches!(
        ack,
        crate::remote::protocol::ServerControlMessage::InputAck {
            accepted_seq: 9,
            committed_seq: 8,
            ..
        }
    ));
    let reset: crate::remote::protocol::ServerControlMessage =
        assert_golden_round_trip(&golden["inputReset"]);
    assert!(matches!(
        reset,
        crate::remote::protocol::ServerControlMessage::InputReset { next_epoch: 3, .. }
    ));
    assert_golden_round_trip::<crate::daemon::protocol::TerminalInputAckSnapshotResp>(
        &golden["terminalInputAckSnapshot"],
    );
    let guard: crate::daemon::protocol::AgentGuardEvent =
        assert_golden_round_trip(&golden["agentGuardEvent"]);
    assert_eq!(guard.degraded_policy_reason, None);

    let minimal: MutationFailedEvent =
        assert_golden_round_trip(&golden["mutationFailedEvent"]["minimal"]);
    assert_eq!(minimal.rollback_revision, None);
    let full: MutationFailedEvent =
        assert_golden_round_trip(&golden["mutationFailedEvent"]["full"]);
    assert_eq!(full.rollback_revision, Some(41));
    let receipt: GitWriteReceipt = assert_golden_round_trip(&golden["gitWriteReceipt"]);
    assert_eq!(
        (receipt.op, receipt.status),
        (GitWriteOp::Push, GitWriteStatus::Applied)
    );

    let states = golden["canonicalDeliveryStates"]
        .as_array()
        .expect("state list");
    let decoded: Vec<crate::agent_control::outcome::CanonicalDeliveryState> =
        states.iter().map(assert_golden_round_trip).collect();
    assert_eq!(decoded.iter().filter(|state| state.is_held()).count(), 1);
    assert!(
        decoded.last().is_some_and(|state| state.is_held()),
        "unknown is held"
    );
}

#[test]
fn tm_payloads_missing_a_request_id_are_refused_without_panicking() {
    assert!(serde_json::from_value::<MutationFailedEvent>(
        json!({"kind": "layoutPut", "code": "X", "message": "m"})
    )
    .is_err());
    assert!(serde_json::from_value::<MutationFailedEvent>(
        json!({"requestId": " ", "kind": "layoutPut", "code": "X", "message": "m"})
    )
    .is_err());
    let mut receipt = tm_golden()["gitWriteReceipt"].clone();
    receipt.as_object_mut().unwrap().remove("requestId");
    assert!(serde_json::from_value::<GitWriteReceipt>(receipt).is_err());
    assert!(
        serde_json::from_value::<crate::daemon::protocol::CommitOwnerResolveReq>(
            json!({"repoId": "repo-1", "commitSha": "abc"})
        )
        .is_err()
    );
    assert!(
        serde_json::from_value::<crate::daemon::protocol::WorkloadWindowAcquireReq>(
            json!({"workload": "build", "weight": 1, "ttlMs": 1000})
        )
        .is_err()
    );
}

#[test]
fn tm_schema_compatibility_matrix_matches_the_golden_fixture() {
    let golden = tm_golden();
    for case in golden["schemaCompatibility"].as_array().expect("case list") {
        let local: SchemaGate = serde_json::from_value(case["local"].clone()).unwrap();
        let peer: SchemaGate = serde_json::from_value(case["peer"].clone()).unwrap();
        let expected: SchemaCompatibility =
            serde_json::from_value(case["expected"].clone()).unwrap();
        assert_eq!(
            classify_schema_compatibility(&local, &peer),
            expected,
            "{case}"
        );
    }
}

#[test]
fn tm_schema_fingerprint_is_deterministic_and_skew_is_compatible() {
    let fingerprint = schema_fingerprint();
    assert_eq!(
        fingerprint,
        schema_fingerprint(),
        "byte-identical across calls"
    );
    assert!(fingerprint.starts_with("sha256:"));
    assert_eq!(fingerprint.len(), "sha256:".len() + 64);
    let mut reversed = wire_schema_tokens();
    reversed.reverse();
    assert_eq!(
        schema_fingerprint_of(&reversed),
        fingerprint,
        "token order does not matter"
    );

    let current = SchemaGate::current();
    assert_eq!(
        classify_schema_compatibility(&current, &current.clone()),
        SchemaCompatibility::Exact
    );

    // A peer that added one optional field differs in fingerprint only: compatible skew.
    let mut grown = wire_schema_tokens();
    grown.push("field:agentStateReport.nextField?".into());
    let skewed = SchemaGate {
        schema_major: Some(SCHEMA_MAJOR),
        schema_fingerprint: Some(schema_fingerprint_of(&grown)),
    };
    assert_ne!(skewed.schema_fingerprint, current.schema_fingerprint);
    assert_eq!(
        classify_schema_compatibility(&current, &skewed),
        SchemaCompatibility::CompatibleSkew
    );

    // A peer that predates the gate is classified, never rejected.
    let legacy = SchemaGate::default();
    assert_eq!(
        serde_json::to_value(&legacy).unwrap(),
        json!({}),
        "unset fields stay off the wire"
    );
    assert_eq!(
        classify_schema_compatibility(&current, &legacy),
        SchemaCompatibility::CompatibleSkew
    );

    // Only a major mismatch is incompatible, even with an identical fingerprint.
    let next_major = SchemaGate {
        schema_major: Some(SCHEMA_MAJOR + 1),
        schema_fingerprint: current.schema_fingerprint.clone(),
    };
    assert_eq!(
        classify_schema_compatibility(&current, &next_major),
        SchemaCompatibility::Incompatible
    );
    assert_eq!(
        classify_schema_compatibility(&next_major, &current),
        SchemaCompatibility::Incompatible
    );
}

#[test]
fn tm_deep_links_match_the_golden_fixture_and_parse_back() {
    let golden = tm_golden();
    for case in golden["deepLinks"].as_array().expect("link list") {
        let panel: DeepLinkPanel = serde_json::from_value(case["panel"].clone()).unwrap();
        let session_ref = case["sessionRef"].as_str().unwrap();
        let link = case["link"].as_str().unwrap();
        assert_eq!(deep_link(panel, session_ref), link);
        assert_eq!(parse_deep_link(link), Some((panel, session_ref.to_owned())));
    }
    assert_eq!(
        decision_deep_link("local:pty-1"),
        "/?panel=decision&session=local%3Apty-1"
    );
    assert_eq!(
        session_deep_link("local:pty-1"),
        "/?panel=session&session=local%3Apty-1"
    );
    for junk in [
        "/?panel=decision",
        "/?session=local%3Apty-1",
        "/?panel=terminal&session=x",
        "/?panel=decision&session=",
        "/?panel=decision&session=%zz",
        "/?panel=decision&session=x&extra=1",
        "?panel=decision&session=x",
    ] {
        assert_eq!(parse_deep_link(junk), None, "{junk}");
    }
}
