//! The lead: the session lane events, the action loop and owner alerts address
//! (omo-gateway's `runtime_config::default_lead`, set at boot). The home messenger says where it
//! is; routine events also go to its home channel's session.
use sqlx::SqlitePool;

use crate::chat::adapter::{adapter_for, default_home, ChannelAdapter};
use crate::chat::session::SessionKey;
use crate::running_bot::BotSlot;

static DEFAULT_LEAD: BotSlot<String> = BotSlot::new();

/// The lead [`resolve`] found for the running bot, then `OMON_LANE_DEFAULT_LEAD`, then `fallback`.
pub fn default_lead_or(fallback: &str) -> String {
    if let Some(lead) = DEFAULT_LEAD.get() {
        return lead;
    }
    crate::hub_env::var("OMON_LANE_DEFAULT_LEAD")
        .ok()
        .map(|lead| lead.trim().to_owned())
        .filter(|lead| !lead.is_empty())
        .unwrap_or_else(|| fallback.to_owned())
}

/// Resolves the lead once per running bot, as omo did at boot: `OMON_LANE_DEFAULT_LEAD`, else
/// what the home messenger (the platform of `fallback`, the first of the adapter table when it is
/// no session) makes the lead, else `fallback`. Every caller after the first gets the same key.
pub async fn resolve(pool: &SqlitePool, owner: &str, fallback: &str) -> String {
    static RESOLVING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let _once = RESOLVING.lock().await;
    if let Some(lead) = DEFAULT_LEAD.get() {
        return lead;
    }
    let configured = crate::hub_env::var("OMON_LANE_DEFAULT_LEAD").ok();
    let adapter = SessionKey::from_storage_key(fallback)
        .ok()
        .and_then(|key| adapter_for(&key.platform))
        .unwrap_or_else(default_home);
    let lead = match settled_lead(adapter, fallback, configured.as_deref()) {
        Some(lead) => Some(lead),
        None => adapter.owner_lead(pool, owner).await,
    };
    match lead {
        Some(lead) => {
            tracing::info!(lead = %lead, "the lead is resolved");
            DEFAULT_LEAD.set(lead.clone());
            lead
        }
        None => {
            tracing::warn!(
                lead = fallback,
                "the owner DM is unknown; lane events keep the configured lead"
            );
            fallback.to_owned()
        }
    }
}

/// The lead known without a lookup: `configured` when set, else `fallback` where the owner's
/// private chat is the lead.
fn settled_lead(
    adapter: &dyn ChannelAdapter,
    fallback: &str,
    configured: Option<&str>,
) -> Option<String> {
    configured
        .map(str::trim)
        .filter(|lead| !lead.is_empty())
        .map(str::to_owned)
        .or_else(|| adapter.leads_with_owner_chat().then(|| fallback.to_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_configured_lead_wins_and_an_owner_chat_leads_without_a_lookup() {
        let chat = adapter_for(crate::chat::telegram::PLATFORM).unwrap();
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
}
