//! Section F (part 1): Presence denied/timeout fails closed with Event::Rejected logged.

use std::sync::Arc;
use std::time::Duration;

use keyferryx_core::presence::{PresenceError, PresenceMethod};
use keyferryx_core::service::{BrokerError, Envelope, Principal};
use serde_json::json;
use tokio::time::timeout;

use super::canary::assert_no_canary;
use super::harness::{scripted, SecurityHarness, STEP};

#[tokio::test]
async fn presence_denied_and_timeout_fail_closed_with_rejected_audit() {
    for failure in [PresenceError::Denied, PresenceError::Timeout] {
        // Given: a broker whose first presence succeeds (seed item), then fails on owner ops.
        let presence = scripted([
            Ok(PresenceMethod::Scripted),
            Err(failure.clone()),
            Err(failure.clone()),
        ]);
        let harness = SecurityHarness::start(presence, Duration::from_millis(800)).await;
        harness.seed_canary_item();

        // When: owner_reveal runs under denied/timed-out presence.
        let reveal_err = harness
            .broker
            .owner_reveal(&harness.item)
            .expect_err("reveal must fail closed");
        assert!(matches!(reveal_err, BrokerError::Presence(_)));
        assert_no_canary("reveal error", reveal_err.to_string().as_bytes());

        // And when: an agent requests a lease and owner_decide runs under denied/timed-out presence.
        let broker = Arc::clone(&harness.broker);
        let item = harness.item.clone();
        let req_task = tokio::spawn(async move {
            let mut principal = Principal::Anonymous;
            let env = Envelope {
                id: "req".to_owned(),
                method: "request_lease".to_owned(),
                params: json!({
                    "item": item.to_string(),
                    "reason": "presence fail-closed check",
                    "purpose": {
                        "kind": "http",
                        "host_allow": ["api.example.com"],
                        "header_name": "Authorization",
                    },
                }),
            };
            keyferryx_core::service::agent::dispatch(&broker, &mut principal, &env, None).await
        });
        let approval_id = timeout(STEP, async {
            loop {
                if let Some(a) = harness
                    .broker
                    .owner_approvals_list()
                    .expect("list approvals")
                    .first()
                {
                    return a.id;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("approval pending");
        let decide_err = harness
            .broker
            .owner_decide(approval_id, true, None, false)
            .await
            .expect_err("owner_decide must fail when presence fails");
        assert!(matches!(decide_err, BrokerError::Presence(_)));
        assert_no_canary("decide error", decide_err.to_string().as_bytes());

        // Then: no lease is granted and Event::Rejected is recorded in audit.
        let req_result = timeout(STEP, req_task)
            .await
            .expect("request timeout")
            .expect("join");
        assert!(
            req_result.is_err(),
            "denied presence must never issue lease"
        );
        let audit = harness.broker.owner_audit_tail(50).expect("audit tail");
        assert!(
            audit
                .iter()
                .filter(|line| line.contains("\"event\":\"rejected\""))
                .count()
                >= 2,
            "expected Event::Rejected entries for reveal + decide: {audit:?}"
        );
        for line in &audit {
            assert_no_canary("audit entry", line.as_bytes());
        }
        harness.stop().await;
    }
}
