//! The Retry card of a Slack message whose outcome cannot be known, as origin/main posted it for
//! an ambiguous owner turn: it may have had effects, so the message route never runs it again by
//! itself (`owner_turn_attempts` keeps it `ambiguous`); only an allowed user's press puts it back
//! on the resume ladder, which the route releases. A card an earlier Ferryx posted names a turn
//! this build no longer knows: its press is answered, never ignored.
use serde_json::{json, Value};
use sqlx::SqlitePool;

const ACTION: &str = "ferryx:message-retry";
const VALUE_PREFIX: &str = "ferryx:message-retry:";
/// The value prefix of the cards an earlier Ferryx posted (`omon:turn-retry:<turn>|<session>`).
const EARLIER_PREFIX: &str = "omon:turn-retry:";
/// What a resume's request id adds to the first message's (the route's `<first>:resume:<n>`).
const RESUME_SUFFIX: &str = ":resume:";

pub const NOT_AUTHORIZED: &str = "You are not allowed to retry this message.";

fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn card_text() -> String {
    crate::locale::text(
        "이 메시지가 처리됐는지 알 수 없어 다시 실행하지 않았어요. 다시 실행하려면 누르세요.",
        "Whether this message ran cannot be known, so it was not run again. Press Retry to run it again.",
    )
}

pub fn blocks(text: &str, request_id: &str) -> Value {
    json!([
        {"type": "section", "text": {"type": "mrkdwn", "text": escape(text)}},
        {"type": "actions", "block_id": format!("{VALUE_PREFIX}{request_id}"), "elements": [{
            "type": "button",
            "text": {"type": "plain_text", "text": crate::locale::text("다시 시도", "Retry")},
            "action_id": ACTION,
            "value": format!("{VALUE_PREFIX}{request_id}"),
            "style": "primary",
        }]},
    ])
}

pub async fn offer(channel: &str, thread: Option<&str>, request_id: &str) {
    let text = card_text();
    let mut body = json!({ "channel": channel, "text": text, "blocks": blocks(&text, request_id) });
    if let Some(thread) = thread {
        body["thread_ts"] = json!(thread);
    }
    if let Err(error) = super::slack_web::post_json("chat.postMessage", &body).await {
        tracing::warn!(%error, request_id, "the retry card was not posted");
    }
}

/// Puts the uncertain message `request_id` back on its resume ladder, released at once. `false`
/// when it is not waiting for a retry (already retried, answered, or never uncertain).
pub async fn claim(pool: &SqlitePool, request_id: &str) -> Result<bool, sqlx::Error> {
    let first = request_id
        .split_once(RESUME_SUFFIX)
        .map_or(request_id, |(first, _)| first);
    let claimed = sqlx::query(
        "UPDATE owner_turn_attempts SET state = 'pending', next_at = ?
          WHERE owner_turn = ? AND state = 'ambiguous'",
    )
    .bind(chrono::Utc::now().to_rfc3339())
    .bind(first)
    .execute(pool)
    .await?
    .rows_affected();
    Ok(claimed > 0)
}

#[derive(Debug, PartialEq, Eq)]
enum Press<'a> {
    Message(&'a str),
    Earlier,
}

fn press(payload: &Value) -> Option<Press<'_>> {
    payload
        .get("actions")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|action| action.get("value").and_then(Value::as_str))
        .find_map(|value| {
            if let Some(id) = value.strip_prefix(VALUE_PREFIX) {
                return (!id.is_empty()).then_some(Press::Message(id));
            }
            value.strip_prefix(EARLIER_PREFIX).map(|_| Press::Earlier)
        })
}

fn click_origin(payload: &Value) -> (&str, String, String) {
    let text = |paths: [&str; 2]| {
        paths
            .iter()
            .find_map(|path| payload.pointer(path).and_then(Value::as_str))
            .unwrap_or_default()
            .to_owned()
    };
    let user = payload
        .pointer("/user/id")
        .and_then(Value::as_str)
        .unwrap_or_default();
    (
        user,
        text(["/channel/id", "/container/channel_id"]),
        text(["/container/message_ts", "/message/ts"]),
    )
}

async fn update_card(channel: &str, ts: &str, line: &str) {
    if channel.is_empty() || ts.is_empty() {
        return;
    }
    let body = json!({
        "channel": channel,
        "ts": ts,
        "text": line,
        "blocks": [{"type": "section", "text": {"type": "mrkdwn", "text": line}}],
    });
    if let Err(error) = super::slack_web::post_json("chat.update", &body).await {
        tracing::warn!(%error, "the retry card was not updated");
    }
}

async fn tell(channel: &str, user: &str, text: &str) {
    if channel.is_empty() || user.is_empty() {
        return;
    }
    let body = json!({ "channel": channel, "user": user, "text": text });
    if let Err(error) = super::slack_web::post_json("chat.postEphemeral", &body).await {
        tracing::warn!(%error, "the answer to a retry press was not posted");
    }
}

/// A press on a retry card; `false` when the payload carries none. Only an allowed user's press
/// of a message still waiting for it queues the retry; any other press changes nothing and is
/// told why.
pub async fn handle_click(pool: &SqlitePool, payload: &Value, allowed_users: &[String]) -> bool {
    let Some(pressed) = press(payload) else {
        return false;
    };
    let (user, channel, ts) = click_origin(payload);
    if user.is_empty() || !allowed_users.iter().any(|id| id == user) {
        tracing::warn!(user, "a retry card press from a user who may not retry");
        tell(&channel, user, NOT_AUTHORIZED).await;
        return true;
    }
    let line = match pressed {
        Press::Earlier => crate::locale::text(
            "이 카드는 업데이트 전의 Ferryx가 보낸 것이라 그 메시지를 다시 실행할 수 없어요. 메시지를 다시 보내 주세요.",
            "This card is from Ferryx before its update, which cannot run that message again. Please send the message again.",
        ),
        Press::Message(request_id) => match claim(pool, request_id).await {
            Ok(true) => crate::locale::text(
                &format!("🔁 <@{user}>님이 다시 시도를 요청했어요. 곧 다시 실행해요."),
                &format!("🔁 Retry requested by <@{user}>. It runs again shortly."),
            ),
            Ok(false) => crate::locale::text(
                "이 재시도 요청은 이미 처리됐어요. 다시 누르지 않으셔도 돼요.",
                "This retry was already handled. No need to press it again.",
            ),
            Err(error) => {
                // The card stays as it is, so the press can be made again.
                tracing::error!(%error, request_id, "the retry of an uncertain message was not queued");
                tell(&channel, user, "The retry could not be queued. Please press it again.").await;
                return true;
            }
        },
    };
    update_card(&channel, &ts, &line).await;
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn clicked(value: &str) -> Value {
        json!({ "user": { "id": "U1" }, "actions": [{ "action_id": ACTION, "value": value }] })
    }

    #[test]
    fn a_press_names_the_message_or_an_earlier_card() {
        let card = blocks("t", "chat:slack:C1:1.2");
        let value = card[1]["elements"][0]["value"].as_str().unwrap();
        assert_eq!(press(&clicked(value)), Some(Press::Message("chat:slack:C1:1.2")));
        assert_eq!(press(&clicked("omon:turn-retry:t1|slack:C1")), Some(Press::Earlier));
        assert_eq!(press(&clicked("ferryx_approval_0")), None);
    }

    async fn pool() -> SqlitePool {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::query(include_str!(
            "../../../ferryx-hub-core/migrations/0085_owner_turn_attempts.sql"
        ))
        .execute(&pool)
        .await
        .unwrap();
        pool
    }

    /// Only an uncertain message is put back, once; a resume's id retries its first message.
    #[tokio::test]
    async fn only_an_uncertain_message_is_retried_once() {
        let pool = pool().await;
        for (turn, state) in [("m1", "ambiguous"), ("m2", "answered")] {
            sqlx::query(
                "INSERT INTO owner_turn_attempts(owner_turn, session_key, attempt, failure, next_at, state)
                 VALUES(?, 's', 0, NULL, NULL, ?)",
            )
            .bind(turn)
            .bind(state)
            .execute(&pool)
            .await
            .unwrap();
        }
        assert!(claim(&pool, "m1:resume:2").await.unwrap());
        assert!(!claim(&pool, "m1").await.unwrap(), "a second press retries nothing");
        assert!(!claim(&pool, "m2").await.unwrap());
        let (state, next_at): (String, Option<String>) = sqlx::query_as(
            "SELECT state, next_at FROM owner_turn_attempts WHERE owner_turn = 'm1'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(state, "pending");
        assert!(next_at.is_some());
    }
}
