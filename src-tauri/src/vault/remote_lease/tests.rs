//! Unit tests for sealed remote lease crypto, HTTP refusal, and capability gating.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use base64::Engine as _;
use keyferryx_core::lease::{ArgSlot, ExecLeaseInput, LeasePurpose};
use keyferryx_core::presence::ScriptedPresence;
use uuid::Uuid;

use crate::remote::attach_identity::load_or_generate_attach_identity;
use crate::vault::broker_host::VaultBrokerHost;

use super::redact::encode_hex;
use super::*;

pub(super) const CANARY: &str = "KFX-CANARY-7f3a9";

pub(super) fn allow_file_identity() {
    #[cfg(target_os = "linux")]
    unsafe {
        std::env::set_var("KEYFERRYX_ALLOW_FILE_IDENTITY", "1");
    }
}

#[cfg(unix)]
pub(super) fn find_printenv() -> PathBuf {
    for candidate in ["/usr/bin/printenv", "/bin/printenv"] {
        let path = PathBuf::from(candidate);
        if path.exists() {
            return path;
        }
    }
    panic!("printenv binary not found at /usr/bin/printenv or /bin/printenv");
}

#[cfg(unix)]
pub(super) fn find_sleep() -> PathBuf {
    for candidate in ["/usr/bin/sleep", "/bin/sleep"] {
        let path = PathBuf::from(candidate);
        if path.exists() {
            return path;
        }
    }
    panic!("sleep binary not found at /usr/bin/sleep or /bin/sleep");
}

pub(super) fn contains_canary_encoding(bytes: &[u8]) -> bool {
    let needles = [
        CANARY.as_bytes().to_vec(),
        STANDARD.encode(CANARY.as_bytes()).into_bytes(),
        URL_SAFE_NO_PAD.encode(CANARY.as_bytes()).into_bytes(),
        encode_hex(CANARY.as_bytes(), false).into_bytes(),
        encode_hex(CANARY.as_bytes(), true).into_bytes(),
    ];
    needles.iter().any(|needle| {
        bytes
            .windows(needle.len())
            .any(|window| window == needle.as_slice())
    })
}

// Needs unix test programs (printenv/sleep).
#[cfg(unix)]
#[test]
fn sealed_lease_roundtrip_hides_canary_and_rejects_wrong_key() {
    let remote_dir = tempfile::tempdir().unwrap();
    let other_dir = tempfile::tempdir().unwrap();
    let remote = load_or_generate_attach_identity(remote_dir.path()).unwrap();
    let other = load_or_generate_attach_identity(other_dir.path()).unwrap();

    let lease_id = Uuid::new_v4();
    let purpose = LeasePurpose::exec(ExecLeaseInput {
        program_path: find_printenv(),
        argv_template: vec![ArgSlot::Literal("VAULT_SECRET".to_owned())],
        env_name: "VAULT_SECRET".to_owned(),
        interpreter_approved: false,
    })
    .unwrap();
    let payload = SealedLeasePayload {
        lease_id,
        item_id: Uuid::new_v4(),
        principal: "ferryx:remote:m1".to_owned(),
        remote_machine_id: "machine-remote-1".to_owned(),
        secret_value: CANARY.to_owned(),
        item_title: "Canary API Key".to_owned(),
        purpose,
        expires_at: now_unix_secs() + 3600,
        max_uses: 3,
    };

    let sealed_b64 = seal_lease_payload(&remote.public_key, "machine-remote-1", &payload).unwrap();
    let sealed_raw = STANDARD.decode(&sealed_b64).unwrap();
    assert!(
        !contains_canary_encoding(sealed_b64.as_bytes()),
        "base64 wire payload must not contain canary in any encoding"
    );
    assert!(
        !contains_canary_encoding(&sealed_raw),
        "raw sealed bytes must not contain canary in any encoding"
    );

    let opened = open_lease_payload(&remote, "machine-remote-1", lease_id, &sealed_b64).unwrap();
    assert_eq!(opened.secret_value, CANARY);
    assert_eq!(opened.lease_id, lease_id);

    let wrong_key = open_lease_payload(&other, "machine-remote-1", lease_id, &sealed_b64)
        .expect_err("wrong recipient key must fail");
    assert_eq!(wrong_key, RemoteLeaseError::UnsealFailed);

    let wrong_machine = open_lease_payload(&remote, "machine-remote-2", lease_id, &sealed_b64)
        .expect_err("wrong machine AAD must fail");
    assert_eq!(wrong_machine, RemoteLeaseError::UnsealFailed);
}

// Needs the Linux file identity the broker opts into for tests (other OSes require the real keystore).
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_request_naming_no_owner_pin_is_denied_before_policy_or_presence() {
    allow_file_identity();
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    let runtime = dir.path().join("runtime");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&runtime).unwrap();

    let mut host = VaultBrokerHost::start_in(
        home,
        runtime,
        Arc::new(ScriptedPresence::new(Vec::new())),
        Duration::ZERO,
    )
    .await;
    let broker = host.broker().expect("broker started").clone();
    let request = VaultLeaseRequestV1 {
        item: Uuid::new_v4().to_string(),
        pin: "not-pinned-by-the-owner".to_owned(),
        reason: "should be refused".to_owned(),
        remote_machine_id: "remote-1".to_owned(),
        remote_attach_pubkey_b64: "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=".to_owned(),
    };

    let err = handle_remote_lease_request(
        &broker,
        dir.path(),
        super::e2e_tests::TEST_PIN_KEY,
        "ferryx:remote:remote-1",
        &request,
    )
    .await
    .expect_err("an unpinned request must be denied");
    assert_eq!(err, RemoteLeaseError::Denied);
    assert_eq!(err.code(), "DENIED");
    host.stop().await.unwrap();
}

#[test]
fn http_purpose_is_refused_before_anything_is_sealed() {
    let remote_dir = tempfile::tempdir().unwrap();
    let remote = load_or_generate_attach_identity(remote_dir.path()).unwrap();
    let remote_pubkey = remote.public_key.clone();
    let broker = RemoteVaultBroker::new(remote, "machine-1".to_owned());
    let http_purpose = Purpose::Http {
        host_allow: vec!["api.example.test".to_owned()],
        header_name: "Authorization".to_owned(),
        scheme_prefix: Some("Bearer ".to_owned()),
    };
    let payload = SealedLeasePayload {
        lease_id: Uuid::new_v4(),
        item_id: Uuid::new_v4(),
        principal: "ferryx:remote:m1".to_owned(),
        remote_machine_id: "machine-1".to_owned(),
        secret_value: CANARY.to_owned(),
        item_title: "Nope".to_owned(),
        purpose: http_purpose,
        expires_at: now_unix_secs() + 60,
        max_uses: 1,
    };

    // Sealed exactly as a master would, so the refusal comes from the remote's purpose gate and
    // not from a failed unseal.
    let grant = VaultLeaseGrantV1 {
        lease_id: payload.lease_id,
        sealed_payload_b64: seal_lease_payload(&remote_pubkey, "machine-1", &payload).unwrap(),
        expires_at: payload.expires_at,
    };
    let err = broker
        .unseal_grant(&grant)
        .expect_err("HTTP purpose must be refused");
    assert_eq!(err, RemoteLeaseError::HttpExecutedOnMasterOnly);
    assert_eq!(err.code(), "HTTP_EXECUTED_ON_MASTER_ONLY");
    assert_eq!(broker.active_grant_count(), 0);
}

#[test]
fn unknown_capability_fails_before_any_payload_is_built() {
    let old_peer = vec!["vault.v1".to_owned(), "handover.v3".to_owned()];
    let err = require_remote_lease_capability(&old_peer).expect_err("old peer must be refused");
    assert_eq!(err, RemoteLeaseError::Unsupported);
    assert_eq!(err.code(), "VAULT_REMOTE_UNSUPPORTED");

    let new_peer = vec![
        "vault.v1".to_owned(),
        VAULT_REMOTE_LEASE_CAPABILITY.to_owned(),
    ];
    require_remote_lease_capability(&new_peer).expect("new peer must be accepted");
}

/// A master refusal relayed back by code reads as the same error on the remote, so the remote's
/// agent sees DENIED or REJECTED instead of a generic unavailable.
#[test]
fn a_master_refusal_code_maps_back_to_the_same_error() {
    for error in [
        RemoteLeaseError::Unsupported,
        RemoteLeaseError::HttpExecutedOnMasterOnly,
        RemoteLeaseError::UnsupportedPurpose,
        RemoteLeaseError::InterpreterNotApproved,
        RemoteLeaseError::Denied,
        RemoteLeaseError::OwnerApprovalRequired,
        RemoteLeaseError::Rejected,
        RemoteLeaseError::Revoked,
        RemoteLeaseError::Expired,
        RemoteLeaseError::MaxUsesExceeded,
        RemoteLeaseError::ProgramChanged,
        RemoteLeaseError::SealFailed,
        RemoteLeaseError::BrokerUnavailable,
        RemoteLeaseError::BindingRefused("MACHINE_IDENTITY_MISMATCH"),
        RemoteLeaseError::BindingRefused("ATTACH_KEY_MISSING"),
        RemoteLeaseError::BindingRefused("ATTACH_KEY_MISMATCH"),
    ] {
        assert_eq!(RemoteLeaseError::from_master_code(error.code()), error);
    }
    assert_eq!(
        RemoteLeaseError::from_master_code("INVALID_REQUEST").code(),
        "INVALID_REQUEST"
    );
    assert_eq!(
        RemoteLeaseError::from_master_code("PAIRED_HOST_REMOTE_ERROR"),
        RemoteLeaseError::BrokerUnavailable
    );
}
