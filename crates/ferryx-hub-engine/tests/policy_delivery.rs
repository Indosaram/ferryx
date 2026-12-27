#![allow(dead_code, unused_imports)]

mod common;
#[path = "policy_delivery/ledger_tests.rs"]
mod ledger_tests;
#[path = "policy_delivery/mirror_tests.rs"]
mod mirror_tests;
#[path = "policy_delivery/report_feedback_tests.rs"]
mod report_feedback_tests;
#[path = "policy_delivery/report_rules_tests.rs"]
mod report_rules_tests;
#[path = "policy_delivery/spend_guard_tests.rs"]
mod spend_guard_tests;
#[path = "policy_delivery/usage_tests.rs"]
mod usage_tests;
