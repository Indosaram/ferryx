use std::collections::BTreeSet;

use ferryx_push::signal::MailSignal;
use serde_json::{json, Value};

/// The phone decodes the same files.
const FIXTURES: [&str; 8] = [
    include_str!("../fixtures/registration-nonce.json"),
    include_str!("../fixtures/gmail-changed.json"),
    include_str!("../fixtures/outlook-arrived.json"),
    include_str!("../fixtures/watched-arrived.json"),
    include_str!("../fixtures/subscription-action.json"),
    include_str!("../fixtures/refresh-pulse.json"),
    include_str!("../fixtures/attention-notice.json"),
    include_str!("../fixtures/sealed-envelope.json"),
];

fn assert_apns(signal: &MailSignal, case: &Value, expected: &Value, filtering: bool) {
    let request = signal.apns_request(case["collapseId"].as_str(), filtering, 1_700_000_000);
    let name = &case["name"];
    assert_eq!(request.push_type, expected["pushType"], "{name}");
    assert_eq!(json!(request.priority), expected["priority"], "{name}");
    assert_eq!(json!(request.collapse_id), expected["collapseId"], "{name}");
    assert_eq!(request.expiration, 1_700_000_000);
    let body: Value = serde_json::from_str(&request.body).unwrap();
    assert_eq!(body, expected["payload"], "{name}");
}

#[test]
fn every_signal_encodes_exactly_as_the_shared_fixtures() {
    let mut kinds = BTreeSet::new();
    for raw in FIXTURES {
        let file: Value = serde_json::from_str(raw).unwrap();
        for case in file["cases"].as_array().unwrap() {
            let signal: MailSignal = serde_json::from_value(case["input"].clone()).unwrap();
            assert_eq!(case["input"]["kind"], file["kind"]);
            kinds.insert(file["kind"].as_str().unwrap().to_string());
            assert_eq!(json!(signal.expires_in_secs()), case["expiresInSecs"]);

            assert_apns(&signal, case, &case["apns"], false);
            let filtered = case.get("apnsWithGmailFiltering").unwrap_or(&case["apns"]);
            assert_apns(&signal, case, filtered, true);

            let mut message = signal.fcm_message("device-token", signal.expires_in_secs());
            assert_eq!(
                message.as_object_mut().unwrap().remove("token"),
                Some(json!("device-token"))
            );
            assert_eq!(message, case["fcm"], "{}", case["name"]);
        }
    }
    assert_eq!(kinds.len(), 8);
}
