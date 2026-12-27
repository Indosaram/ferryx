#![allow(dead_code, unused_imports)]

#[path = "policy_delivery/autonomy_delivery_tests.rs"]
mod autonomy_delivery_tests;
#[path = "policy_delivery/chat_gate_delivery_tests.rs"]
mod chat_gate_delivery_tests;
mod common;
#[path = "policy_delivery/config_messenger_tests.rs"]
mod config_messenger_tests;
#[path = "policy_delivery/inbox_sources_delivery_tests.rs"]
mod inbox_sources_delivery_tests;
#[path = "policy_delivery/judge_delivery_tests.rs"]
mod judge_delivery_tests;
#[path = "policy_delivery/ledger_tests.rs"]
mod ledger_tests;
#[path = "policy_delivery/measurements_usage_tests.rs"]
mod measurements_usage_tests;
#[path = "policy_delivery/mirror_tests.rs"]
mod mirror_tests;
#[path = "policy_delivery/outages_delivery_tests.rs"]
mod outages_delivery_tests;
#[path = "policy_delivery/outbound_rate_delivery_tests.rs"]
mod outbound_rate_delivery_tests;
#[path = "policy_delivery/outbound_redact_delivery_tests.rs"]
mod outbound_redact_delivery_tests;
#[path = "policy_delivery/owner_alert_delivery_tests.rs"]
mod owner_alert_delivery_tests;
#[path = "policy_delivery/owner_directives_delivery_tests.rs"]
mod owner_directives_delivery_tests;
#[path = "policy_delivery/reply_delivery_tests.rs"]
mod reply_delivery_tests;
#[path = "policy_delivery/report_feedback_tests.rs"]
mod report_feedback_tests;
#[path = "policy_delivery/report_gate_delivery_tests.rs"]
mod report_gate_delivery_tests;
#[path = "policy_delivery/report_rules_tests.rs"]
mod report_rules_tests;
#[path = "policy_delivery/spend_guard_tests.rs"]
mod spend_guard_tests;
#[path = "policy_delivery/usage_tests.rs"]
mod usage_tests;
