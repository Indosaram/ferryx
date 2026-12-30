//! Public lease contract: issuance, verification, revocation and fail-safe state.

use std::{collections::HashMap, fs, path::Path};

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use keyferryx_core::{
    identity::{load_for_broker, DeviceId, Identity, MemoryStore},
    lease::{
        anchored_min_epoch, hash_executable, is_interpreter, issue, open_anchored, render_argv,
        revoke_all, revoke_item, revoke_lease, revoke_principal, sync_epoch_anchor, verify,
        verify_readonly, ArgSlot, ExecLeaseInput, HttpPurpose, Lease, LeaseError, LeaseInput,
        LeasePurpose, LeaseStateStore, LeaseStoreError, Purpose, DEFAULT_TTL, MAX_TTL,
    },
    store::Store,
};
use uuid::Uuid;

const NOW: i64 = 1_800_000_000;

fn identity() -> Identity {
    load_for_broker(&MemoryStore::default(), DeviceId::new()).unwrap()
}

fn item_id() -> Uuid {
    Uuid::new_v4()
}

fn lease_input(principal: &str, max_uses: u32, ttl: i64) -> LeaseInput {
    LeaseInput {
        lease_id: Uuid::new_v4(),
        item_id: item_id(),
        principal: principal.to_owned(),
        machine_id: "machine-a".to_owned(),
        purpose: Purpose::SshAskpass {
            host: "git.example.test".to_owned(),
        },
        issued_at: NOW,
        expires_at: NOW + ttl,
        max_uses,
        nonce: [7; 16],
    }
}

fn fixture<'a>(
    identity: &'a Identity,
    home: &Path,
    principal: &str,
    max_uses: u32,
    ttl: i64,
) -> (Lease, LeaseStateStore<'a>, String) {
    let lease = Lease::new(lease_input(principal, max_uses, ttl)).unwrap();
    let mut store = LeaseStateStore::open(home, identity).unwrap();
    let token = issue(identity, &lease, &mut store).unwrap();
    (lease, store, token)
}

fn vault<'a>(home: &Path, id: &'a Identity) -> Store<'a> {
    Store::open(home, id, &[id.recipient()]).unwrap()
}

#[cfg(unix)]
#[test]
fn issue_refuses_unapproved_interpreter_purpose() {
    // Given
    let program =
        fs::canonicalize("/bin/sh").unwrap_or_else(|_| Path::new("/bin/sh").to_path_buf());
    // When
    let result = LeasePurpose::exec(ExecLeaseInput {
        program_path: program,
        argv_template: vec![],
        env_name: "TOKEN".to_owned(),
        interpreter_approved: false,
    });
    // Then
    assert!(matches!(result, Err(LeaseError::InterpreterNotApproved)));
}

#[test]
fn verify_readonly_checks_every_invariant_without_consuming() {
    // Given
    let identity = identity();
    let home = tempfile::tempdir().unwrap();
    let (lease, mut store, token) = fixture(&identity, home.path(), "agent-1", 1, DEFAULT_TTL);
    revoke_lease(&mut store, lease.lease_id).unwrap();
    // When
    let result = verify_readonly(&token, NOW, "machine-a", "agent-1", &store);
    // Then
    assert!(matches!(result, Err(LeaseError::Revoked)));
    assert_eq!(store.uses(&lease.lease_id), 0);
}

#[test]
fn verify_readonly_accepts_a_live_lease_without_consuming() {
    // Given
    let identity = identity();
    let home = tempfile::tempdir().unwrap();
    let (lease, store, token) = fixture(&identity, home.path(), "agent-1", 1, DEFAULT_TTL);
    // When
    let result = verify_readonly(&token, NOW, "machine-a", "agent-1", &store);
    let verified = result.expect("live lease");
    // Then
    assert_eq!(verified.lease_id, lease.lease_id);
    assert_eq!(store.uses(&lease.lease_id), 0);
}

#[test]
fn verify_readonly_rejects_overused_leases() {
    // Given
    let identity = identity();
    let home = tempfile::tempdir().unwrap();
    let (_lease, mut store, token) = fixture(&identity, home.path(), "agent-1", 1, DEFAULT_TTL);
    verify(&token, NOW, "machine-a", "agent-1", &mut store).unwrap();
    // When
    let result = verify_readonly(&token, NOW, "machine-a", "agent-1", &store);
    // Then
    assert!(matches!(result, Err(LeaseError::MaxUsesExceeded)));
}

#[test]
fn verify_readonly_rejects_wrong_principal_and_machine() {
    // Given
    let identity = identity();
    let home = tempfile::tempdir().unwrap();
    let (_lease, store, token) = fixture(&identity, home.path(), "agent-1", 2, DEFAULT_TTL);
    // When
    let machine = verify_readonly(&token, NOW, "machine-b", "agent-1", &store);
    let principal = verify_readonly(&token, NOW, "machine-a", "agent-2", &store);
    // Then
    assert!(matches!(machine, Err(LeaseError::MachineMismatch)));
    assert!(matches!(principal, Err(LeaseError::PrincipalMismatch)));
}

#[test]
fn verify_readonly_rejects_expired_and_clock_skewed_leases() {
    // Given
    let identity = identity();
    let home = tempfile::tempdir().unwrap();
    let (_lease, store, token) = fixture(&identity, home.path(), "agent-1", 2, 60);
    // When
    let expired = verify_readonly(&token, NOW + 60, "machine-a", "agent-1", &store);
    let skewed = verify_readonly(&token, NOW - 61, "machine-a", "agent-1", &store);
    // Then
    assert!(matches!(expired, Err(LeaseError::Expired)));
    assert!(matches!(skewed, Err(LeaseError::ClockSkew)));
}

#[test]
fn verify_increments_uses_and_rejects_at_max_uses() {
    // Given
    let identity = identity();
    let home = tempfile::tempdir().unwrap();
    let (lease, mut store, token) = fixture(&identity, home.path(), "agent-1", 2, DEFAULT_TTL);
    // When
    let first = verify(&token, NOW, "machine-a", "agent-1", &mut store);
    let second = verify(&token, NOW + 1, "machine-a", "agent-1", &mut store);
    let third = verify(&token, NOW + 2, "machine-a", "agent-1", &mut store);
    // Then
    assert!(first.is_ok());
    assert!(second.is_ok());
    assert!(matches!(third, Err(LeaseError::MaxUsesExceeded)));
    assert_eq!(store.uses(&lease.lease_id), 2);
}

#[test]
fn verify_rejects_a_one_byte_mutation_as_bad_signature() {
    // Given
    let identity = identity();
    let home = tempfile::tempdir().unwrap();
    let (_lease, mut store, token) = fixture(&identity, home.path(), "agent-1", 3, DEFAULT_TTL);
    let (payload, signature) = token.split_once('.').unwrap();
    let mut bytes = URL_SAFE_NO_PAD.decode(signature).unwrap();
    let last = bytes.len().saturating_sub(1);
    bytes[last] ^= 1;
    let forged = format!("{payload}.{}", URL_SAFE_NO_PAD.encode(bytes));
    // When
    let result = verify(&forged, NOW, "machine-a", "agent-1", &mut store);
    // Then
    assert!(matches!(result, Err(LeaseError::BadSignature)));
}

#[test]
fn verify_rejects_expired_leases() {
    // Given
    let identity = identity();
    let home = tempfile::tempdir().unwrap();
    let (_lease, mut store, token) = fixture(&identity, home.path(), "agent-1", 3, 60);
    // When
    let result = verify(&token, NOW + 60, "machine-a", "agent-1", &mut store);
    // Then
    assert!(matches!(result, Err(LeaseError::Expired)));
}

#[test]
fn verify_rejects_future_issuance_beyond_clock_skew() {
    // Given
    let identity = identity();
    let home = tempfile::tempdir().unwrap();
    let (_lease, mut store, token) = fixture(&identity, home.path(), "agent-1", 3, 900);
    // When
    let result = verify(&token, NOW - 61, "machine-a", "agent-1", &mut store);
    // Then
    assert!(matches!(result, Err(LeaseError::ClockSkew)));
}

#[test]
fn verify_rejects_wrong_machine_and_principal() {
    // Given
    let identity = identity();
    let home = tempfile::tempdir().unwrap();
    let (_lease, mut store, token) = fixture(&identity, home.path(), "agent-1", 3, DEFAULT_TTL);
    // When
    let machine = verify(&token, NOW, "machine-b", "agent-1", &mut store);
    let principal = verify(&token, NOW, "machine-a", "agent-2", &mut store);
    // Then
    assert!(matches!(machine, Err(LeaseError::MachineMismatch)));
    assert!(matches!(principal, Err(LeaseError::PrincipalMismatch)));
}

#[test]
fn revocations_by_id_principal_item_and_all_block_verification() {
    // Given
    let identity = identity();
    let home = tempfile::tempdir().unwrap();
    let (lease, mut store, token) = fixture(&identity, home.path(), "agent-1", 3, DEFAULT_TTL);
    let (_principal_lease, mut principal_store, principal_token) =
        fixture(&identity, home.path(), "agent-2", 3, DEFAULT_TTL);
    let (item_lease, mut item_store, item_token) =
        fixture(&identity, home.path(), "agent-3", 3, DEFAULT_TTL);
    let (all_lease, mut all_store, all_token) =
        fixture(&identity, home.path(), "agent-4", 3, DEFAULT_TTL);
    // When / Then
    revoke_lease(&mut store, lease.lease_id).unwrap();
    assert!(matches!(
        verify(&token, NOW, "machine-a", "agent-1", &mut store),
        Err(LeaseError::Revoked)
    ));
    revoke_principal(&mut principal_store, "agent-2").unwrap();
    assert!(matches!(
        verify(
            &principal_token,
            NOW,
            "machine-a",
            "agent-2",
            &mut principal_store
        ),
        Err(LeaseError::Revoked)
    ));
    revoke_item(&mut item_store, item_lease.item_id).unwrap();
    assert!(matches!(
        verify(&item_token, NOW, "machine-a", "agent-3", &mut item_store),
        Err(LeaseError::Revoked)
    ));
    revoke_all(&mut all_store).unwrap();
    assert!(matches!(
        verify(&all_token, NOW, "machine-a", "agent-4", &mut all_store),
        Err(LeaseError::Revoked)
    ));
    let reopened = LeaseStateStore::open(home.path(), &identity).unwrap();
    assert!(reopened.is_revoked(&all_lease.lease_id));
}

#[test]
fn tampered_state_file_blocks_all_previously_valid_tokens() {
    // Given
    let identity = identity();
    let home = tempfile::tempdir().unwrap();
    let (_lease, _store, token) = fixture(&identity, home.path(), "agent-1", 3, DEFAULT_TTL);
    let path = home.path().join("leases.json");
    let original = String::from_utf8(fs::read(&path).unwrap()).unwrap();
    let tampered = original.replacen('"', "!", 1);
    fs::write(&path, tampered).unwrap();
    let mut reopened = LeaseStateStore::open(home.path(), &identity).unwrap();
    // When
    let result = verify(&token, NOW, "machine-a", "agent-1", &mut reopened);
    // Then
    assert!(matches!(result, Err(LeaseError::Revoked)));
    assert!(reopened.integrity_failed());
    assert!(matches!(
        reopened.persist(),
        Err(LeaseStoreError::IntegrityFailed)
    ));
}

#[cfg(unix)]
#[test]
fn symlink_to_interpreter_is_classified_after_canonicalization() {
    // Given
    let home = tempfile::tempdir().unwrap();
    let link = home.path().join("safe-name");
    std::os::unix::fs::symlink("/bin/sh", &link).unwrap();
    // When
    let verdict = is_interpreter(&link);
    // Then
    assert!(verdict);
}

#[test]
fn version_suffixed_and_uppercase_interpreter_names_are_classified() {
    // Given / When / Then
    assert!(is_interpreter(Path::new("python3.12")));
    assert!(is_interpreter(Path::new("PWSH.EXE")));
    assert!(!is_interpreter(Path::new("/usr/bin/gh")));
}

#[test]
fn non_canonical_program_paths_are_refused() {
    // Given
    let home = tempfile::tempdir().unwrap();
    let relative = home.path().join("../bin/foo");
    // When
    let input = ExecLeaseInput {
        program_path: relative,
        argv_template: vec![],
        env_name: "TOKEN".to_owned(),
        interpreter_approved: false,
    };
    let result = LeasePurpose::exec(input);
    // Then
    assert!(matches!(result, Err(LeaseError::NonCanonicalPath)));
}

#[test]
fn http_purpose_uses_one_header_and_no_secret_template() {
    // Given / When
    let purpose = HttpPurpose::new(
        vec!["api.example.test".to_owned()],
        "Authorization",
        Some("Bearer ".to_owned()),
    )
    .unwrap();
    // Then
    assert_eq!(purpose.header_name, "Authorization");
    assert_eq!(purpose.scheme_prefix.as_deref(), Some("Bearer "));
    assert!(HttpPurpose::new(vec![], "Authorization", None).is_err());
    assert!(HttpPurpose::new(vec!["h".into()], "Bad Header", None).is_err());
}

#[test]
fn render_argv_accepts_valid_param_and_rejects_invalid_params() {
    // Given
    let slots = vec![
        ArgSlot::Literal("run".to_owned()),
        ArgSlot::Param {
            name: "tag".to_owned(),
            pattern: "[a-z]+".to_owned(),
        },
    ];
    let valid = HashMap::from([("tag".to_owned(), "release".to_owned())]);
    let missing = HashMap::new();
    let mismatched = HashMap::from([("tag".to_owned(), "bad;rm".to_owned())]);
    let too_long = HashMap::from([("tag".to_owned(), "x".repeat(257))]);
    let nul = HashMap::from([("tag".to_owned(), "a\0b".to_owned())]);
    let extra = HashMap::from([
        ("tag".to_owned(), "ok".to_owned()),
        ("other".to_owned(), "x".to_owned()),
    ]);
    // When / Then
    assert_eq!(render_argv(&slots, &valid).unwrap(), vec!["run", "release"]);
    assert!(matches!(
        render_argv(&slots, &missing),
        Err(LeaseError::MissingParam(_))
    ));
    assert!(matches!(
        render_argv(&slots, &mismatched),
        Err(LeaseError::PatternMismatch(_))
    ));
    assert!(matches!(
        render_argv(&slots, &too_long),
        Err(LeaseError::ParamTooLong)
    ));
    assert!(matches!(
        render_argv(&slots, &nul),
        Err(LeaseError::NulByte)
    ));
    assert!(matches!(
        render_argv(&slots, &extra),
        Err(LeaseError::UnexpectedParam(_))
    ));
}

#[test]
fn zero_and_overlong_ttls_are_refused() {
    // Given / When / Then
    assert_eq!(DEFAULT_TTL, 3600);
    assert_eq!(MAX_TTL, 86_400);
    assert!(Lease::validate_ttl(0).is_err());
    assert!(Lease::validate_ttl(MAX_TTL + 1).is_err());
    assert!(Lease::validate_ttl(MAX_TTL).is_ok());
}

#[test]
fn hash_executable_digests_file_bytes() {
    // Given
    let home = tempfile::tempdir().unwrap();
    let path = home.path().join("fixture");
    fs::write(&path, b"executable").unwrap();
    // When
    let digest = hash_executable(&path).unwrap();
    // Then
    assert_ne!(digest, [0; 32]);
    assert_eq!(digest, hash_executable(&path).unwrap());
}

#[test]
fn token_never_contains_secret_values() {
    // Given
    let identity = identity();
    let home = tempfile::tempdir().unwrap();
    let (_lease, _store, token) = fixture(&identity, home.path(), "agent-1", 3, DEFAULT_TTL);
    // When / Then
    assert!(token.split_once('.').is_some());
    assert!(!token.contains("KFX-CANARY-7f3a9"));
}

#[test]
fn deleting_leases_json_revokes_every_previously_issued_token() {
    // D1 regression.
    // Given
    let identity = identity();
    let home = tempfile::tempdir().unwrap();
    let (_lease, mut store, token) = fixture(&identity, home.path(), "agent-1", 3, DEFAULT_TTL);
    assert!(verify(&token, NOW, "machine-a", "agent-1", &mut store).is_ok());
    fs::remove_file(home.path().join("leases.json")).unwrap();
    // When
    let mut reopened = LeaseStateStore::open(home.path(), &identity).unwrap();
    let result = verify(&token, NOW + 1, "machine-a", "agent-1", &mut reopened);
    // Then
    assert!(matches!(result, Err(LeaseError::Revoked)));
}

#[test]
fn restoring_an_older_signed_snapshot_below_the_vault_anchor_fails_closed() {
    // D2 regression.
    // Given
    let identity = identity();
    let home = tempfile::tempdir().unwrap();
    let (_lease, mut store, token) = fixture(&identity, home.path(), "agent-1", 1, DEFAULT_TTL);
    let anchor_epoch = store.state_epoch();
    let path = home.path().join("leases.json");
    let snapshot = fs::read(&path).unwrap();
    verify(&token, NOW, "machine-a", "agent-1", &mut store).unwrap();
    let mut vault = vault(home.path(), &identity);
    sync_epoch_anchor(&mut vault, store.state_epoch()).unwrap();
    assert_eq!(anchored_min_epoch(&vault).unwrap(), store.state_epoch());
    assert!(store.state_epoch() > anchor_epoch);
    fs::write(&path, snapshot).unwrap();
    // When
    let mut reopened = open_anchored(home.path(), &identity, &vault).unwrap();
    let result = verify(&token, NOW + 1, "machine-a", "agent-1", &mut reopened);
    // Then
    assert!(reopened.integrity_failed());
    assert!(matches!(result, Err(LeaseError::Revoked)));
}

#[test]
fn issue_rejects_zero_and_overlong_ttl_on_hand_built_lease() {
    // D3 regression.
    // Given
    let identity = identity();
    let home = tempfile::tempdir().unwrap();
    let mut store = LeaseStateStore::open(home.path(), &identity).unwrap();
    let zero = Lease {
        expires_at: NOW,
        max_uses: 3,
        ..Lease::new(lease_input("agent-1", 3, DEFAULT_TTL)).unwrap()
    };
    let overlong = Lease {
        expires_at: NOW + MAX_TTL + 1,
        ..Lease::new(lease_input("agent-2", 3, DEFAULT_TTL)).unwrap()
    };
    let no_uses = Lease {
        max_uses: 0,
        ..Lease::new(lease_input("agent-3", 1, DEFAULT_TTL)).unwrap()
    };
    // When
    let zero_result = issue(&identity, &zero, &mut store);
    let long_result = issue(&identity, &overlong, &mut store);
    let uses_result = issue(&identity, &no_uses, &mut store);
    // Then
    assert!(matches!(zero_result, Err(LeaseError::InvalidTtl(_))));
    assert!(matches!(long_result, Err(LeaseError::InvalidTtl(_))));
    assert!(matches!(uses_result, Err(LeaseError::InvalidMaxUses)));
}

#[test]
fn issue_rejects_forged_purpose_on_hand_built_lease() {
    // D3 purpose regression.
    // Given
    let identity = identity();
    let home = tempfile::tempdir().unwrap();
    let mut store = LeaseStateStore::open(home.path(), &identity).unwrap();
    let bad_http = Lease {
        purpose: Purpose::Http {
            host_allow: vec![],
            header_name: "Authorization".to_owned(),
            scheme_prefix: None,
        },
        ..Lease::new(lease_input("agent-1", 1, DEFAULT_TTL)).unwrap()
    };
    let bad_exec = Lease {
        purpose: Purpose::Exec {
            program_path: Path::new("../relative").to_path_buf(),
            program_sha256: [0; 32],
            argv_template: vec![],
            env_name: "TOKEN".to_owned(),
            interpreter_approved: false,
        },
        ..Lease::new(lease_input("agent-2", 1, DEFAULT_TTL)).unwrap()
    };
    // When
    let http_result = issue(&identity, &bad_http, &mut store);
    let exec_result = issue(&identity, &bad_exec, &mut store);
    // Then
    assert!(matches!(http_result, Err(LeaseError::EmptyHostAllowlist)));
    assert!(matches!(exec_result, Err(LeaseError::NonCanonicalPath)));
}

#[test]
fn crlf_scheme_prefix_is_refused_by_constructor_and_issue() {
    // D4 regression.
    // Given
    let identity = identity();
    let home = tempfile::tempdir().unwrap();
    let mut store = LeaseStateStore::open(home.path(), &identity).unwrap();
    let poisoned = HttpPurpose::new(
        vec!["api.example.test".to_owned()],
        "Authorization",
        Some("Bearer \r\nX-Injected: 1".to_owned()),
    );
    let lease = Lease {
        purpose: Purpose::Http {
            host_allow: vec!["api.example.test".to_owned()],
            header_name: "Authorization".to_owned(),
            scheme_prefix: Some("Bearer \r\nX-Injected: 1".to_owned()),
        },
        ..Lease::new(lease_input("agent-1", 1, DEFAULT_TTL)).unwrap()
    };
    // When
    let issued = issue(&identity, &lease, &mut store);
    // Then
    assert!(matches!(poisoned, Err(LeaseError::InvalidSchemePrefix)));
    assert!(issued.is_err());
}

#[test]
fn unknown_field_in_signed_leases_json_fails_closed() {
    // D5 regression.
    // Given
    let identity = identity();
    let home = tempfile::tempdir().unwrap();
    let (_lease, _store, token) = fixture(&identity, home.path(), "agent-1", 3, DEFAULT_TTL);
    let path = home.path().join("leases.json");
    let original: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    let injected = serde_json::to_string(&serde_json::json!({
        "device_id": original["device_id"].clone(),
        "state_epoch": original["state_epoch"].clone(),
        "records": original["records"].clone(),
        "revoked_principals": original["revoked_principals"].clone(),
        "revoked_items": original["revoked_items"].clone(),
        "revoke_all": original["revoke_all"].clone(),
        "signature": original["signature"].clone(),
        "extra": 1,
    }))
    .unwrap();
    fs::write(&path, injected).unwrap();
    // When
    let mut reopened = LeaseStateStore::open(home.path(), &identity).unwrap();
    let result = verify(&token, NOW, "machine-a", "agent-1", &mut reopened);
    // Then
    assert!(reopened.integrity_failed());
    assert!(matches!(result, Err(LeaseError::Revoked)));
}
