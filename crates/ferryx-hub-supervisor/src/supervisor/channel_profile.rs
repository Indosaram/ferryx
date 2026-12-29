//! What the owner set for a shared channel's bot, carried to that channel's pane session as
//! origin/main's channel turns carried it: the persona (a profile route's or the bot profile's
//! system prompt) becomes part of the session's launch instructions, and the route's model is
//! the model the pane is launched with unless the owner chose one for the session.

use std::sync::{Arc, Mutex, PoisonError};

use serde::{Deserialize, Serialize};
use sqlx::SqlitePool;

use crate::chat::router::ProfileRouter;
use crate::chat::session::SessionKey;
use crate::error::Result;

/// The `hub_meta` key prefix of a channel's profile, by the channel's session address.
const KEY: &str = "channel-profile:";

static ROUTES: Mutex<Option<Arc<ProfileRouter>>> = Mutex::new(None);

/// The persona and model of one channel; both empty when the owner set neither.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChannelProfile {
    pub persona: Option<String>,
    pub model: Option<String>,
}

impl ChannelProfile {
    fn is_empty(&self) -> bool {
        self.persona.is_none() && self.model.is_none()
    }
}

/// Makes `routes` the profile routes of the running hub (the hub config's `profileRoutes`).
pub fn install(routes: ProfileRouter) {
    *ROUTES.lock().unwrap_or_else(PoisonError::into_inner) = Some(Arc::new(routes));
}

fn routes() -> Option<Arc<ProfileRouter>> {
    ROUTES
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
}

/// The profile of the chat `key`: the matching profile route first, else the profile of the bot
/// that received it.
pub async fn of_chat(pool: &SqlitePool, key: &SessionKey) -> Result<ChannelProfile> {
    let routed = routes().and_then(|routes| {
        routes.match_session(key).map(|route| ChannelProfile {
            persona: route.system_prompt.clone(),
            model: route.model.clone(),
        })
    });
    let mut profile = routed.unwrap_or_default();
    if let Some(bot) = key.bot_id.as_deref().filter(|bot| !bot.is_empty()) {
        let row: Option<(Option<String>, Option<String>)> =
            sqlx::query_as("SELECT system_prompt, model FROM bot_profiles WHERE bot_id = ?")
                .bind(bot)
                .fetch_optional(pool)
                .await?;
        if let Some((persona, model)) = row {
            profile.persona = profile.persona.or(persona);
            profile.model = profile.model.or(model);
        }
    }
    if profile.persona.is_none() {
        profile.persona = inherited_persona(pool, key).await?;
    }
    let trimmed = |text: Option<String>| {
        text.map(|text| text.trim().to_owned())
            .filter(|text| !text.is_empty())
    };
    Ok(ChannelProfile {
        persona: trimmed(profile.persona),
        model: trimmed(profile.model),
    })
}

/// The persona the newest chat session of the same platform and bot carries (the gateway stored
/// it from the bot persona), as origin/main's Slack turns inherited it.
async fn inherited_persona(pool: &SqlitePool, key: &SessionKey) -> Result<Option<String>> {
    let suffix = key
        .bot_id
        .as_deref()
        .map(|bot| format!("%|{}:{bot}", bot.len()))
        .unwrap_or_else(|| "%".into());
    Ok(sqlx::query_scalar(
        "SELECT json_extract(state_json, '$.system_prompt') FROM sessions
          WHERE platform = ? AND session_key LIKE ?
            AND json_extract(state_json, '$.system_prompt') IS NOT NULL
          ORDER BY updated_at DESC LIMIT 1",
    )
    .bind(&key.platform)
    .bind(suffix)
    .fetch_optional(pool)
    .await?)
}

/// Records `profile` for the channel session at `address`, which its next launch applies.
pub async fn remember(pool: &SqlitePool, address: &str, profile: &ChannelProfile) -> Result<()> {
    let key = format!("{KEY}{address}");
    if profile.is_empty() {
        sqlx::query("DELETE FROM hub_meta WHERE key = ?")
            .bind(key)
            .execute(pool)
            .await?;
        return Ok(());
    }
    let json = serde_json::to_string(profile)
        .map_err(|error| crate::error::HubError::message(error.to_string()))?;
    sqlx::query("INSERT OR REPLACE INTO hub_meta(key, value) VALUES(?, ?)")
        .bind(key)
        .bind(json)
        .execute(pool)
        .await?;
    Ok(())
}

/// The profile recorded for the channel session at `address`.
pub async fn at(pool: &SqlitePool, address: &str) -> Result<ChannelProfile> {
    let stored: Option<String> = sqlx::query_scalar("SELECT value FROM hub_meta WHERE key = ?")
        .bind(format!("{KEY}{address}"))
        .fetch_optional(pool)
        .await?;
    Ok(stored
        .and_then(|json| serde_json::from_str(&json).ok())
        .unwrap_or_default())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A bot's profile and the persona the gateway stored for the platform's sessions are what a
    /// channel of that bot gets; a profile route wins over both.
    #[tokio::test]
    async fn a_channel_gets_its_bots_profile_or_the_inherited_persona() {
        let pool = crate::storage::memory().await.unwrap();
        let mut key = SessionKey::new("slack", Some("T1"), "C1", None::<String>, "");
        assert_eq!(
            of_chat(&pool, &key).await.unwrap(),
            ChannelProfile::default()
        );

        sqlx::query(
            "INSERT INTO sessions (session_key, platform, channel_id, user_id, state_json, updated_at)
             VALUES ('slack|older', 'slack', 'C9', 'U9', '{\"system_prompt\":\"Speak as the desk bot.\"}', '2026-12-29T00:00:00Z')",
        )
        .execute(&pool)
        .await
        .unwrap();
        let inherited = of_chat(&pool, &key).await.unwrap();
        assert_eq!(inherited.persona.as_deref(), Some("Speak as the desk bot."));

        sqlx::query(
            "INSERT INTO bot_profiles (bot_id, name, model, system_prompt)
             VALUES ('B1', 'desk', 'bot-model', 'You are the release desk.')",
        )
        .execute(&pool)
        .await
        .unwrap();
        key.bot_id = Some("B1".into());
        let bot = of_chat(&pool, &key).await.unwrap();
        assert_eq!(bot.persona.as_deref(), Some("You are the release desk."));
        assert_eq!(bot.model.as_deref(), Some("bot-model"));

        remember(&pool, "slack:T1:C1", &bot).await.unwrap();
        assert_eq!(at(&pool, "slack:T1:C1").await.unwrap(), bot);
        remember(&pool, "slack:T1:C1", &ChannelProfile::default())
            .await
            .unwrap();
        assert_eq!(
            at(&pool, "slack:T1:C1").await.unwrap(),
            ChannelProfile::default()
        );
    }
}
