use keyferryx_core::policy::{AskReason, PolicyDecision, PolicyEngine, PolicyPurposeKind};
use uuid::Uuid;

use super::shared::{policy, request_with};

#[test]
fn principal_and_machine_globs_support_star_and_question_mark() {
    let item = Uuid::new_v4();
    let policy = policy(&format!(
        r#"
[[rule]]
match = {{ principal = "ferryx:ws1:*", machine = "host-?", item = "{item}", purpose = "*" }}
action = "allow"
"#
    ));
    let engine = PolicyEngine::new(&policy);

    let matches = engine.evaluate(&request_with(
        "ferryx:ws1:session",
        "host-1",
        item,
        &[],
        PolicyPurposeKind::Exec,
        false,
    ));
    let wrong_principal = engine.evaluate(&request_with(
        "ferryx:ws2:session",
        "host-1",
        item,
        &[],
        PolicyPurposeKind::Exec,
        false,
    ));
    let wrong_machine = engine.evaluate(&request_with(
        "ferryx:ws1:session",
        "host-12",
        item,
        &[],
        PolicyPurposeKind::Exec,
        false,
    ));

    assert!(matches!(matches, PolicyDecision::Allow { .. }));
    assert!(matches!(
        wrong_principal,
        PolicyDecision::Ask {
            reason: AskReason::NoMatchingRule,
            ..
        }
    ));
    assert!(matches!(
        wrong_machine,
        PolicyDecision::Ask {
            reason: AskReason::NoMatchingRule,
            ..
        }
    ));
}
/// D1: a `*` glob must match a value whose prefix the earlier deny glob already
/// claimed entirely. `agent*` matching `agent` used to fall through to the
/// catch-all allow, turning an explicit deny into an allow.
#[test]
fn deny_glob_before_a_catchall_allow_still_denies_the_exact_prefix() {
    let item = Uuid::new_v4();
    let policy = policy(&format!(
        r#"
[[rule]]
match = {{ principal = "agent*", machine = "*", item = "*", purpose = "*" }}
action = "deny"

[[rule]]
match = {{ principal = "*", machine = "*", item = "{item}", purpose = "*" }}
action = "allow"
"#
    ));
    let engine = PolicyEngine::new(&policy);

    let denied = engine.evaluate(&request_with(
        "agent",
        "host-1",
        item,
        &[],
        PolicyPurposeKind::Exec,
        false,
    ));
    let allowed = engine.evaluate(&request_with(
        "operator",
        "host-1",
        item,
        &[],
        PolicyPurposeKind::Exec,
        false,
    ));

    assert!(matches!(denied, PolicyDecision::Deny { .. }), "{denied:?}");
    assert!(
        matches!(allowed, PolicyDecision::Allow { .. }),
        "{allowed:?}"
    );
}
