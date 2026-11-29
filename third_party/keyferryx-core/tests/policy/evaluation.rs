use keyferryx_core::policy::{AskReason, PolicyDecision, PolicyEngine, PolicyPurposeKind};
use uuid::Uuid;

use super::shared::{policy, request, request_with, DEFAULT_MAX_USES, DEFAULT_TTL_SECS};

#[test]
fn first_matching_rule_denies_when_deny_is_written_before_allow() {
    let item = Uuid::new_v4();
    let policy = policy(&format!(
        r#"
[[rule]]
match = {{ principal = "*", machine = "*", item = "{}", purpose = "*" }}
action = "deny"

[[rule]]
match = {{ principal = "*", machine = "*", item = "*", purpose = "*" }}
action = "allow"
"#,
        item
    ));

    let decision = PolicyEngine::new(&policy).evaluate(&request(item, PolicyPurposeKind::Exec));

    assert!(matches!(
        decision,
        PolicyDecision::Deny { ref reason } if reason == "matched rule denied"
    ));
}

#[test]
fn first_matching_rule_allows_when_allow_is_written_before_deny() {
    let item = Uuid::new_v4();
    let policy = policy(&format!(
        r#"
[[rule]]
match = {{ principal = "*", machine = "*", item = "{}", purpose = "exec" }}
action = "allow"
ttl = "30m"
max_uses = 3

[[rule]]
match = {{ principal = "*", machine = "*", item = "*", purpose = "*" }}
action = "deny"
"#,
        item
    ));

    let decision = PolicyEngine::new(&policy).evaluate(&request(item, PolicyPurposeKind::Exec));

    assert!(matches!(
        decision,
        PolicyDecision::Allow { ttl, max_uses }
            if ttl.as_secs() == 1_800 && max_uses == 3
    ));
}

#[test]
fn empty_policy_asks_for_every_item() {
    let empty = policy("");
    let engine = PolicyEngine::new(&empty);
    let item = Uuid::new_v4();

    let decision = engine.evaluate(&request(item, PolicyPurposeKind::Http));

    assert!(matches!(
        decision,
        PolicyDecision::Ask {
            reason: AskReason::NoMatchingRule,
            ttl,
            max_uses,
        } if ttl.as_secs() == DEFAULT_TTL_SECS && max_uses == DEFAULT_MAX_USES
    ));
}

#[test]
fn unmatched_request_asks_instead_of_allowing() {
    let item = Uuid::new_v4();
    let other = Uuid::new_v4();
    let policy = policy(&format!(
        r#"
[[rule]]
match = {{ principal = "*", machine = "*", item = "{other}", purpose = "http" }}
action = "allow"
"#
    ));

    let decision = PolicyEngine::new(&policy).evaluate(&request(item, PolicyPurposeKind::Http));

    assert!(matches!(
        decision,
        PolicyDecision::Ask {
            reason: AskReason::NoMatchingRule,
            ..
        }
    ));
}

#[test]
fn item_matcher_accepts_an_exact_uuid() {
    let item = Uuid::new_v4();
    let other = Uuid::new_v4();
    let policy = policy(&format!(
        r#"
[[rule]]
match = {{ principal = "*", machine = "*", item = "{item}", purpose = "*" }}
action = "allow"
"#
    ));
    let engine = PolicyEngine::new(&policy);

    let hits = engine.evaluate(&request(item, PolicyPurposeKind::Ssh));
    let misses = engine.evaluate(&request(other, PolicyPurposeKind::Ssh));

    assert!(matches!(hits, PolicyDecision::Allow { .. }));
    assert!(matches!(
        misses,
        PolicyDecision::Ask {
            reason: AskReason::NoMatchingRule,
            ..
        }
    ));
}

#[test]
fn item_matcher_accepts_a_tag_and_the_wildcard() {
    let item = Uuid::new_v4();
    let policy = policy(
        r#"
[[rule]]
match = { principal = "*", machine = "*", item = "tag:github", purpose = "*" }
action = "allow"

[[rule]]
match = { principal = "*", machine = "*", item = "*", purpose = "browser" }
action = "allow"
"#,
    );
    let engine = PolicyEngine::new(&policy);
    let tagged = request_with(
        "other",
        "other",
        item,
        &["github", "work"],
        PolicyPurposeKind::Exec,
        false,
    );
    let untagged = request_with(
        "other",
        "other",
        item,
        &[],
        PolicyPurposeKind::Browser,
        false,
    );

    assert!(matches!(
        engine.evaluate(&tagged),
        PolicyDecision::Allow { .. }
    ));
    assert!(matches!(
        engine.evaluate(&untagged),
        PolicyDecision::Allow { .. }
    ));
}

#[test]
fn interpreter_exec_forces_ask_even_when_an_allow_rule_matches() {
    let item = Uuid::new_v4();
    for purpose in ["exec", "*"] {
        let policy = policy(&format!(
            r#"
[[rule]]
match = {{ principal = "*", machine = "*", item = "*", purpose = "{purpose}" }}
action = "allow"
"#
        ));
        let mut req = request(item, PolicyPurposeKind::Exec);
        req.is_interpreter_exec = true;

        let decision = PolicyEngine::new(&policy).evaluate(&req);

        assert!(matches!(
            decision,
            PolicyDecision::Ask {
                reason: AskReason::InterpreterRequiresApproval,
                ttl,
                max_uses,
            } if ttl.as_secs() == DEFAULT_TTL_SECS && max_uses == DEFAULT_MAX_USES
        ));
    }
}

#[test]
fn interpreter_exec_does_not_downgrade_a_deny_rule() {
    let item = Uuid::new_v4();
    let policy = policy(&format!(
        r#"
[[rule]]
match = {{ principal = "*", machine = "*", item = "{item}", purpose = "exec" }}
action = "deny"
"#
    ));
    let mut req = request(item, PolicyPurposeKind::Exec);
    req.is_interpreter_exec = true;

    let decision = PolicyEngine::new(&policy).evaluate(&req);

    assert!(matches!(decision, PolicyDecision::Deny { .. }));
}
