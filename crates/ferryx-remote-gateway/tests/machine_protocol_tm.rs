
#[allow(dead_code)]
mod hermetic_home {
    use std::{ffi::OsString, path::PathBuf, sync::OnceLock};

    pub const ISOLATED_HOME_ENV: &str = "FERRYX_TEST_HOME";
    static HOME: OnceLock<PathBuf> = OnceLock::new();

    extern "C" fn isolate_home() {
        if std::env::var_os(ISOLATED_HOME_ENV).is_some() {
            return;
        }
        let started = std::time::UNIX_EPOCH
            .elapsed()
            .map_or(0, |elapsed| elapsed.as_nanos());
        let home = std::env::temp_dir().join(format!(
            "ferryx-test-home-{}-{started}",
            std::process::id()
        ));
        let _ = std::fs::create_dir(&home);
        let real = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"));
        for (key, dir) in [("CARGO_HOME", ".cargo"), ("RUSTUP_HOME", ".rustup")] {
            if let (None, Some(real)) = (std::env::var_os(key), real.as_ref()) {
                std::env::set_var(key, PathBuf::from(real).join(dir));
            }
        }
        for key in [
            "FERRYX_DATA_DIR",
            "FERRYX_SESSION_DIR",
            "XDG_CONFIG_HOME",
            "XDG_DATA_HOME",
        ] {
            std::env::remove_var(key);
        }
        let value = OsString::from(&home);
        std::env::set_var("HOME", &value);
        if cfg!(windows) {
            for key in ["USERPROFILE", "LOCALAPPDATA", "APPDATA"] {
                std::env::set_var(key, &value);
            }
            for dir in ["Roaming", "Local"] {
                let _ = std::fs::create_dir_all(home.join("AppData").join(dir));
            }
        }
        std::env::set_var(ISOLATED_HOME_ENV, &value);
        let _ = HOME.set(home);
        unsafe { libc::atexit(remove_home) };
    }

    extern "C" fn remove_home() {
        if let Some(home) = HOME.get() {
            let _ = std::fs::remove_dir_all(home);
        }
    }

    #[used]
    #[cfg_attr(target_os = "linux", link_section = ".init_array")]
    #[cfg_attr(
        target_os = "macos",
        link_section = "__DATA,__mod_init_func,mod_init_funcs"
    )]
    #[cfg_attr(windows, link_section = ".CRT$XCU")]
    static ISOLATE_HOME: extern "C" fn() = isolate_home;
}

#[cfg(target_os = "macos")]
mod test_descriptor_limit {
    extern "C" fn raise_on_start() {
        ferryx_foundation::fd_limit::raise_file_descriptor_limit();
    }

    #[used]
    #[link_section = "__DATA,__mod_init_func,mod_init_funcs"]
    static RAISE_ON_START: extern "C" fn() = raise_on_start;
}

// The team-machine golden wire fixture spans the machine protocol and the gateway's own messages,
// so it is checked here, above both.
use ferryx_daemon_client::remote::machine_protocol::*;
use serde::Serialize;
use serde_json::{json, Value};

const TM_WIRE_GOLDEN: &str = include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/../../src-tauri/src/remote/fixtures/tm_wire_golden.json"));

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
        json!(ferryx_daemon_client::daemon::protocol::TEAM_MACHINE_CAPABILITIES),
        "the capability strings are frozen"
    );

    // An older reporter's frame decodes with the new fields absent and re-encodes unchanged.
    let legacy: ferryx_daemon_client::daemon::protocol::AgentStateReport =
        assert_golden_round_trip(&golden["agentStateReport"]["legacy"]);
    assert_eq!(
        (
            legacy.files,
            legacy.last_action,
            legacy.degraded_policy_reason
        ),
        (None, None, None)
    );
    let full: ferryx_daemon_client::daemon::protocol::AgentStateReport =
        assert_golden_round_trip(&golden["agentStateReport"]["full"]);
    assert_eq!(full.files.as_deref().map(<[String]>::len), Some(2));

    let write: ferryx_reference_chat::protocol::ClientControlMessage =
        assert_golden_round_trip(&golden["remoteWrite"]["legacy"]);
    assert!(matches!(
        write,
        ferryx_reference_chat::protocol::ClientControlMessage::RemoteWrite {
            input_seq: None,
            payload_sha256: None,
            ..
        }
    ));
    let write: ferryx_reference_chat::protocol::ClientControlMessage =
        assert_golden_round_trip(&golden["remoteWrite"]["sequenced"]);
    assert!(matches!(
        write,
        ferryx_reference_chat::protocol::ClientControlMessage::RemoteWrite {
            input_epoch: Some(2),
            input_seq: Some(9),
            ..
        }
    ));
    let ack: ferryx_reference_chat::protocol::ServerControlMessage =
        assert_golden_round_trip(&golden["inputAck"]);
    assert!(matches!(
        ack,
        ferryx_reference_chat::protocol::ServerControlMessage::InputAck {
            accepted_seq: 9,
            committed_seq: 8,
            ..
        }
    ));
    let reset: ferryx_reference_chat::protocol::ServerControlMessage =
        assert_golden_round_trip(&golden["inputReset"]);
    assert!(matches!(
        reset,
        ferryx_reference_chat::protocol::ServerControlMessage::InputReset { next_epoch: 3, .. }
    ));
    assert_golden_round_trip::<ferryx_daemon_client::daemon::protocol::TerminalInputAckSnapshotResp>(
        &golden["terminalInputAckSnapshot"],
    );
    let guard: ferryx_daemon_client::daemon::protocol::AgentGuardEvent =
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
    let decoded: Vec<ferryx_agent_control::outcome::CanonicalDeliveryState> =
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
        serde_json::from_value::<ferryx_daemon_client::daemon::protocol::CommitOwnerResolveReq>(
            json!({"repoId": "repo-1", "commitSha": "abc"})
        )
        .is_err()
    );
    assert!(
        serde_json::from_value::<ferryx_daemon_client::daemon::protocol::WorkloadWindowAcquireReq>(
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
