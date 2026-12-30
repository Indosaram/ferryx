//! The retry card of a turn the hub will not replay by itself: an attempt whose outcome is unknown
//! may already have run, so only an allowed user's press queues it again. A press by anybody else
//! changes nothing.
use serde_json::{json, Value};
use sqlx::SqlitePool;

pub const NOT_AUTHORIZED: &str = "You are not authorized to answer this approval request.";

fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn text_blocks(text: &str) -> Value {
    json!([{"type": "section", "text": {"type": "mrkdwn", "text": text}}])
}

async fn update_card(channel: &str, ts: &str, text: &str) {
    let body = json!({"channel": channel, "ts": ts, "text": text, "blocks": text_blocks(text)});
    if let Err(error) = super::slack_web::post_json("chat.update", &body).await {
        tracing::warn!(%error, "approval card was not updated");
    }
}

/// Who clicked a card, and the channel and message ts of the card.
fn click_origin(payload: &Value) -> (&str, String, String) {
    let user = payload
        .pointer("/user/id")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let channel = payload
        .pointer("/channel/id")
        .or_else(|| payload.pointer("/container/channel_id"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let ts = payload
        .pointer("/container/message_ts")
        .or_else(|| payload.pointer("/message/ts"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    (user, channel, ts)
}

/// False (after telling the clicker so) when `user` may not answer the hub's cards.
async fn click_allowed(payload: &Value, user: &str, allowed_users: &[String]) -> bool {
    if !user.is_empty() && allowed_users.iter().any(|id| id == user) {
        return true;
    }
    tracing::warn!(user, "rejected Slack card click from unauthorized user");
    let url = payload
        .get("response_url")
        .and_then(Value::as_str)
        .filter(|_| crate::holder::is_holder_now());
    if let Some(url) = url {
        let _ = super::slack::http_client(url)
            .post(url)
            .timeout(std::time::Duration::from_secs(15))
            .json(&json!({"response_type": "ephemeral", "replace_original": false, "text": NOT_AUTHORIZED}))
            .send()
            .await;
    }
    false
}

/// Button value prefix of the retry card of an owner turn the hub will not replay by itself:
/// `omon:turn-retry:<owner turn>|<session key>`.
const RETRY_PREFIX: &str = "omon:turn-retry:";

/// The card line once a press has no turn left to retry.
pub fn stale_retry() -> String {
    crate::locale::text(
        "이 재시도 요청은 이미 처리됐어요. 다시 누르지 않으셔도 돼요.",
        "This retry was already handled. No need to press it again.",
    )
}

/// A card that states `text` and offers the owner a one-tap retry of `owner_turn`.
pub fn retry_blocks(text: &str, session_key: &str, owner_turn: &str) -> Value {
    let value = format!("{RETRY_PREFIX}{owner_turn}|{session_key}");
    json!([
        {"type": "section", "text": {"type": "mrkdwn", "text": escape(text)}},
        {"type": "actions", "block_id": format!("{RETRY_PREFIX}{owner_turn}"), "elements": [{
            "type": "button",
            "text": {"type": "plain_text", "text": crate::locale::text("다시 시도", "Retry")},
            "action_id": "omon:turn-retry",
            "value": value,
            "style": "primary",
        }]},
    ])
}

/// Posts the one retry card of an owner turn whose outcome is unknown.
pub async fn post_retry_card(
    channel: &str,
    thread: Option<&str>,
    text: &str,
    session_key: &str,
    owner_turn: &str,
) -> crate::error::Result<()> {
    let mut body = json!({
        "channel": channel,
        "text": text,
        "blocks": retry_blocks(text, session_key, owner_turn),
    });
    if let Some(thread) = thread {
        body["thread_ts"] = json!(thread);
    }
    super::slack_web::post_json("chat.postMessage", &body)
        .await
        .map(|_| ())
}

/// A press on a retry card. Returns false when the payload carries no retry card. Only an
/// allowed user's press of a turn still waiting on it queues the resume; any other press
/// changes nothing.
pub async fn handle_retry_click(
    pool: &SqlitePool,
    payload: &Value,
    allowed_users: &[String],
) -> bool {
    let Some(raw) = payload
        .get("actions")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|action| action.get("value").and_then(Value::as_str))
        .find_map(|value| value.strip_prefix(RETRY_PREFIX))
    else {
        return false;
    };
    let (user, channel, ts) = click_origin(payload);
    if !click_allowed(payload, user, allowed_users).await {
        return true;
    }
    let Some((owner_turn, session_key)) = raw
        .split_once('|')
        .filter(|(turn, key)| !turn.is_empty() && !key.is_empty())
    else {
        tracing::warn!("retry card click carried a malformed value");
        return true;
    };
    let line = match super::slack_turn::retry_ambiguous_turn(pool, session_key, owner_turn).await {
        Ok(true) => crate::locale::text(
            &format!("🔁 <@{user}>님이 다시 시도를 요청했어요. 곧 이어서 처리할게요."),
            &format!("🔁 Retry requested by <@{user}>. The hub will pick it up shortly."),
        ),
        Ok(false) => stale_retry(),
        Err(error) => {
            // The card stays as it is, so the owner can press it again.
            tracing::error!(%error, "owner retry of an ambiguous turn was not queued");
            return true;
        }
    };
    if !channel.is_empty() && !ts.is_empty() {
        update_card(&channel, &ts, &line).await;
    }
    true
}
