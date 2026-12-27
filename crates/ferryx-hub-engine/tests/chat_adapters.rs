#![allow(dead_code, unused_imports)]

mod common;

#[path = "chat_adapters/adapter_contract_tests.rs"]
mod adapter_contract_tests;
#[path = "chat_adapters/chat_adapter_tests.rs"]
mod chat_adapter_tests;
#[path = "chat_adapters/chat_approval_tests.rs"]
mod chat_approval_tests;
#[path = "chat_adapters/chat_claims_tests.rs"]
mod chat_claims_tests;
#[path = "chat_adapters/chat_commands_tests.rs"]
mod chat_commands_tests;
#[path = "chat_adapters/chat_debounce_tests.rs"]
mod chat_debounce_tests;
#[path = "chat_adapters/chat_fence_tests.rs"]
mod chat_fence_tests;
#[path = "chat_adapters/chat_intake_tests.rs"]
mod chat_intake_tests;
#[path = "chat_adapters/chat_router_tests.rs"]
mod chat_router_tests;
#[path = "chat_adapters/chat_session_tests.rs"]
mod chat_session_tests;
#[path = "chat_adapters/chat_slack_lead_tests.rs"]
mod chat_slack_lead_tests;
#[path = "chat_adapters/chat_transcript_tests.rs"]
mod chat_transcript_tests;
#[path = "chat_adapters/chat_turns_tests.rs"]
mod chat_turns_tests;
#[path = "chat_adapters/discord_supervisor_tests.rs"]
mod discord_supervisor_tests;
#[path = "chat_adapters/id_literal_tests.rs"]
mod id_literal_tests;
#[path = "chat_adapters/slack_turn_inbox_tests.rs"]
mod slack_turn_inbox_tests;
#[path = "chat_adapters/slash_schedule_tests.rs"]
mod slash_schedule_tests;

#[path = "chat_adapters/question_posts_tests.rs"]
mod question_posts_tests;
