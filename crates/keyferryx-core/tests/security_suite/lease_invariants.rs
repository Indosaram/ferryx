//! Section F (part 2): Lease replay, expiry, revocation, state tamper, and purpose mismatch.

use std::sync::Arc;
use std::time::Duration;

use keyferryx_core::identity::{load_for_broker, DeviceId, MemoryStore};
use keyferryx_core::lease::{
    issue, revoke_lease, verify, HttpPurpose, Lease, LeaseError, LeaseInput, LeasePurpose,
    LeaseStateStore,
};
use keyferryx_core::service::owner::RevokeTarget;
use keyferryx_core::service::{Envelope, Principal};
use serde_json::json;
use uuid::Uuid;

use super::canary::assert_no_canary;
use super::harness::{accepting, SecurityHarness};

fn sample_lease(issued_at: i64, ttl: i64, max_uses: u32) -> Lease {
    let purpose = LeasePurpose::http(
        HttpPurpose::new(vec!["api.example.com".to_owned()], "Authorization", None)
            .expect("http purpose"),
    )
    .expect("purpose");
    Lease::new(LeaseInput {
        lease_id: Uuid::new_v4(),
        item_id: Uuid::new_v4(),
        principal: "agent:sec".to_owned(),
        machine_id: "sec-machine".to_owned(),
        purpose,
        issued_at,
        expires_at: issued_at + ttl,
        max_uses,
        nonce: [7_u8; 16],
    })
    .expect("valid lease")
}

#[test]
fn lease_replay_expiry_revocation_tamper_and_scope_mismatches_are_refused() {
    // Given: a signed lease state store and a single-use lease (`max_uses = 1`).
    let home = tempfile::tempdir().expect("tempdir");
    let identity = load_for_broker(&MemoryStore::default(), DeviceId::new()).expect("identity");
    let mut state = LeaseStateStore::open(home.path(), &identity).expect("open state");
    let now = 1_700_000_000_i64;
    let lease = sample_lease(now, 300, 1);
    let token = issue(&identity, &lease, &mut state).expect("issue lease");
    assert_no_canary("lease token", token.as_bytes());

    // 1. Wrong principal / wrong machine / future clock skew / forged signature fail before use.
    assert!(matches!(
        verify(&token, now, "sec-machine", "agent:other", &mut state),
        Err(LeaseError::PrincipalMismatch)
    ));
    assert!(matches!(
        verify(&token, now, "other-machine", "agent:sec", &mut state),
        Err(LeaseError::MachineMismatch)
    ));
    assert!(matches!(
        verify(&token, now - 120, "sec-machine", "agent:sec", &mut state),
        Err(LeaseError::ClockSkew)
    ));
    let mut forged = token.clone().into_bytes();
    let last = forged.len() - 1;
    forged[last] = if forged[last] == b'A' { b'B' } else { b'A' };
    let forged = String::from_utf8(forged).expect("utf8");
    assert!(matches!(
        verify(&forged, now, "sec-machine", "agent:sec", &mut state),
        Err(LeaseError::BadSignature | LeaseError::MalformedToken)
    ));

    // 2. First use succeeds; second use (replay) fails with MaxUsesExceeded.
    verify(&token, now, "sec-machine", "agent:sec", &mut state).expect("first use ok");
    assert!(matches!(
        verify(&token, now, "sec-machine", "agent:sec", &mut state),
        Err(LeaseError::MaxUsesExceeded)
    ));

    // 3. Expired lease fails with Expired.
    let expiring = sample_lease(now, 60, 5);
    let exp_token = issue(&identity, &expiring, &mut state).expect("issue expiring");
    assert!(matches!(
        verify(&exp_token, now + 61, "sec-machine", "agent:sec", &mut state),
        Err(LeaseError::Expired)
    ));

    // 4. Revoked lease fails with Revoked.
    let revocable = sample_lease(now, 300, 5);
    let rev_token = issue(&identity, &revocable, &mut state).expect("issue revocable");
    revoke_lease(&mut state, revocable.lease_id).expect("revoke lease");
    assert!(matches!(
        verify(&rev_token, now, "sec-machine", "agent:sec", &mut state),
        Err(LeaseError::Revoked)
    ));

    // 5. Tampering leases.json fails closed by revoking all tokens.
    let active = sample_lease(now, 300, 5);
    let active_token = issue(&identity, &active, &mut state).expect("issue active");
    let state_path = home.path().join("leases.json");
    let mut raw = std::fs::read(&state_path).expect("read leases.json");
    raw.push(b'x');
    std::fs::write(&state_path, raw).expect("corrupt leases.json");
    let mut reloaded = LeaseStateStore::open(home.path(), &identity).expect("reload");
    assert!(reloaded.integrity_failed());
    assert!(matches!(
        verify(
            &active_token,
            now,
            "sec-machine",
            "agent:sec",
            &mut reloaded
        ),
        Err(LeaseError::Revoked)
    ));
}

#[tokio::test]
async fn wrong_purpose_and_owner_revoke_are_enforced_end_to_end() {
    // Given: a broker issuing an HTTP lease to an authenticated principal.
    let harness = SecurityHarness::start(accepting(), Duration::from_secs(3)).await;
    harness.seed_canary_item();
    let cap = harness
        .broker
        .owner_mint_session_capability("agent:sec:purpose")
        .expect("mint cap");
    let mut principal = Principal::Agent {
        name: "agent:sec:purpose".to_owned(),
        capability: cap,
    };
    let broker = Arc::clone(&harness.broker);
    let approver = tokio::spawn(async move {
        for _ in 0..400 {
            if let Some(a) = broker.owner_approvals_list().expect("list").first() {
                broker
                    .owner_decide(a.id, true, None, false)
                    .await
                    .expect("approve");
                return;
            }
            tokio::task::yield_now().await;
        }
        panic!("approval never pending");
    });
    let grant = keyferryx_core::service::agent::dispatch(
        &harness.broker,
        &mut principal,
        &Envelope {
            id: "l1".to_owned(),
            method: "request_lease".to_owned(),
            params: json!({
                "item": harness.item.to_string(),
                "reason": "purpose mismatch test",
                "purpose": {
                    "kind": "http",
                    "host_allow": ["api.example.com"],
                    "header_name": "Authorization",
                },
            }),
        },
        None,
    )
    .await
    .expect("http lease granted");
    approver.await.expect("approver");
    let token = grant["token"].as_str().expect("token");
    let lease_id = Uuid::parse_str(grant["lease_id"].as_str().expect("id")).expect("uuid");

    // When: that HTTP lease token is submitted to `exec`.
    let err = keyferryx_core::service::agent::dispatch(
        &harness.broker,
        &mut principal,
        &Envelope {
            id: "wrong-purpose".to_owned(),
            method: "exec".to_owned(),
            params: json!({ "lease_token": token }),
        },
        None,
    )
    .await
    .expect_err("HTTP lease must not execute a program");
    // Then: refused with WRONG_PURPOSE.
    assert_eq!(keyferryx_core::service::error_code(&err), "WRONG_PURPOSE");

    // And after owner revokes the lease, HTTP dispatch rejects it as LEASE_FAILED.
    harness
        .broker
        .owner_revoke(RevokeTarget::Lease(lease_id))
        .expect("revoke lease");
    let revoked_err = keyferryx_core::service::agent::dispatch(
        &harness.broker,
        &mut principal,
        &Envelope {
            id: "revoked-http".to_owned(),
            method: "http_request".to_owned(),
            params: json!({
                "lease_token": token,
                "method": "GET",
                "url": "https://api.example.com/",
                "headers": {},
            }),
        },
        None,
    )
    .await
    .expect_err("revoked lease must fail");
    assert_eq!(
        keyferryx_core::service::error_code(&revoked_err),
        "LEASE_FAILED"
    );
    harness.stop().await;
}
