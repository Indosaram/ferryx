#![allow(dead_code, unused_imports)]

mod common;

#[path = "ops_cron_inbox/control_tests.rs"]
mod control_tests;
#[path = "ops_cron_inbox/cron_pin_tests.rs"]
mod cron_pin_tests;
#[path = "ops_cron_inbox/cron_presets_tests.rs"]
mod cron_presets_tests;
#[path = "ops_cron_inbox/cron_remediate_goal_tests.rs"]
mod cron_remediate_goal_tests;
#[path = "ops_cron_inbox/cron_tests.rs"]
mod cron_tests;
#[path = "ops_cron_inbox/inbox_cards_approval_tests.rs"]
mod inbox_cards_approval_tests;
#[path = "ops_cron_inbox/inbox_cards_slack_tests.rs"]
mod inbox_cards_slack_tests;
#[path = "ops_cron_inbox/inbox_mail_tests.rs"]
mod inbox_mail_tests;
#[path = "ops_cron_inbox/report_adoption_status_tests.rs"]
mod report_adoption_status_tests;
#[path = "ops_cron_inbox/report_mutation_status_tests.rs"]
mod report_mutation_status_tests;
#[path = "ops_cron_inbox/schedule_delivery_tests.rs"]
mod schedule_delivery_tests;
#[path = "ops_cron_inbox/schedule_held_notice_tests.rs"]
mod schedule_held_notice_tests;
#[path = "ops_cron_inbox/schedule_home_channel_tests.rs"]
mod schedule_home_channel_tests;
#[path = "ops_cron_inbox/secretary_brief_tests.rs"]
mod secretary_brief_tests;
#[path = "ops_cron_inbox/secretary_cli_tests.rs"]
mod secretary_cli_tests;
#[path = "ops_cron_inbox/secretary_deliver_tests.rs"]
mod secretary_deliver_tests;
#[path = "ops_cron_inbox/secretary_store_tests.rs"]
mod secretary_store_tests;
#[path = "ops_cron_inbox/secretary_tests.rs"]
mod secretary_tests;
#[path = "ops_cron_inbox/secretary_tools_tests.rs"]
mod secretary_tools_tests;
