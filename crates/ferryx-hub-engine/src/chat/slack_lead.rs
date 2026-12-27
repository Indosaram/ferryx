//! The Slack owner DM as the lead, and the home channel its reports are copied to
//! (omo-gateway's `slack::home::owner_dm_key` and `report_key`).
use sqlx::SqlitePool;

use super::session::SessionKey;

/// The stored owner DM, opened with `conversations.open` when the hub has none yet.
pub(super) async fn resolve_owner_dm(pool: &SqlitePool, owner: &str) -> Option<String> {
    let lead = owner_dm_lead(pool, owner, None).await;
    #[cfg(feature = "hub-slack")]
    if lead.is_none() {
        let opened = crate::chat::slack::open_owner_dm(owner).await;
        return owner_dm_lead(pool, owner, opened).await;
    }
    lead
}

/// The owner's Slack DM session key: the DM session omo-gateway
/// (or this hub) already keeps for the owner, else `opened` (channel, bot user) from
/// `conversations.open`, which is persisted like omo's `persist_session`.
pub async fn owner_dm_lead(
    pool: &SqlitePool,
    owner: &str,
    opened: Option<(String, String)>,
) -> Option<String> {
    if let Some((channel, bot)) = opened {
        let key = SessionKey::new("slack", None::<String>, channel, None::<String>, owner)
            .with_bot_id(bot)
            .storage_key();
        let _ = sqlx::query(
            "INSERT INTO sessions (session_key, platform, guild_id, channel_id, thread_id, user_id, state_json, updated_at)
             SELECT ?, 'slack', NULL, ?, NULL, ?, '{}', ?
             WHERE NOT EXISTS (SELECT 1 FROM sessions WHERE session_key = ?)",
        )
        .bind(&key)
        .bind(SessionKey::from_storage_key(&key).ok()?.channel_id)
        .bind(owner)
        .bind(chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Micros, false))
        .bind(&key)
        .execute(pool)
        .await;
        return Some(key);
    }
    known_owner_dm(pool, owner).await
}

/// The newest stored Slack DM session of the owner.
pub async fn known_owner_dm(pool: &SqlitePool, owner: &str) -> Option<String> {
    let rows: Vec<String> = sqlx::query_scalar(
        "SELECT session_key FROM sessions
         WHERE platform = 'slack' AND guild_id IS NULL AND (thread_id IS NULL OR thread_id = '')
           AND user_id = ? AND channel_id LIKE 'D%'
         ORDER BY updated_at DESC",
    )
    .bind(owner)
    .fetch_all(pool)
    .await
    .ok()?;
    rows.into_iter()
        .find(|raw| SessionKey::from_storage_key(raw).is_ok_and(|key| key.bot_id.is_some()))
}

/// omo's `report_key`: the first home channel's session in the team the bot talks in, carrying
/// the lead's bot id. `None` when the lead is not a Slack DM or no home channel is set.
pub async fn report_target(pool: &SqlitePool, lead: &SessionKey) -> Option<SessionKey> {
    if lead.platform != "slack" || lead.guild_id.is_some() {
        return None;
    }
    let home = crate::hub_env::var("SLACK_HOME_CHANNEL")
        .ok()
        .as_deref()
        .and_then(crate::config::normalize_slack_home)?;
    let team: Option<String> = sqlx::query_scalar(
        "SELECT guild_id FROM sessions WHERE platform = 'slack' AND guild_id IS NOT NULL AND guild_id <> ''
         ORDER BY updated_at DESC LIMIT 1",
    )
    .fetch_optional(pool)
    .await
    .ok()
    .flatten();
    let team = team.filter(|team| !team.is_empty())?;
    let mut key = SessionKey::new("slack", Some(team), home, None::<String>, "");
    if let Some(bot) = lead.bot_id.as_deref() {
        key = key.with_bot_id(bot);
    }
    Some(key)
}
