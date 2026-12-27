use ferryx_hub_engine::chat::adapter::{adapter_for, default_home, ChannelAdapter};
use ferryx_hub_engine::chat::session::SessionKey;
use ferryx_hub_engine::lanes::lead::*;
use ferryx_hub_engine::running_bot::BotSlot;
use sqlx::SqlitePool;

#[test]
fn a_configured_lead_wins_and_an_owner_chat_leads_without_a_lookup() {
    let chat = adapter_for(ferryx_hub_engine::chat::telegram::PLATFORM).unwrap();
    assert_eq!(
        settled_lead(chat, "chat-key", None).as_deref(),
        Some("chat-key")
    );
    assert_eq!(
        settled_lead(chat, "chat-key", Some("  ")).as_deref(),
        Some("chat-key")
    );
    assert_eq!(
        settled_lead(chat, "chat-key", Some("lead-x")).as_deref(),
        Some("lead-x")
    );
    assert_eq!(settled_lead(default_home(), "meta", None), None);
}
