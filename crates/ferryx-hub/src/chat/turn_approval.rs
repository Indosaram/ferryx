//! omo-gateway's Slack approval card for omo turns. With full access off, a tool request the
//! gateway policy would decline is put to the owner instead: a card in the session's Slack
//! thread with Allow Once / Allow Session / Always Allow / Deny (`omon:approval:{id}:{choice}`,
//! omo's values). The engine waits on the answer up to `APPROVAL_TIMEOUT_SECS` (omo: 1800s);
//! an unanswered card, or one whose turn ended, is marked expired. Only allowed users may
//! click; "Allow Session" covers the same action signature for the rest of the session and
//! "Always Allow" adds it to the approval allowlist. A destructive or external request
//! ([`crate::security::destructive_frame`]) gets a card with Allow Once / Deny only and is asked
//! again every time.
use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use serde_json::{json, Value};
use sqlx::SqlitePool;
use tokio::sync::oneshot;
use uuid::Uuid;

use crate::meta::omo_client::{Approver, OwnerAnswer};

const PREFIX: &str = "omon:approval:";
pub const EXPIRED_TEXT: &str = "⌛ Approval expired";
pub const STALE_APPROVAL: &str =
    "이 승인 요청은 이미 처리됐거나 만료됐어요. 다시 누르지 않으셔도 돼요.";
/// English form of [`STALE_APPROVAL`].
pub const STALE_APPROVAL_EN: &str =
    "This approval request was already handled or has expired. No need to press it again.";

/// The stale-card text in the owner's language.
pub fn stale_approval() -> &'static str {
    crate::locale::current().pick(STALE_APPROVAL, STALE_APPROVAL_EN)
}
pub const NOT_AUTHORIZED: &str = "You are not authorized to answer this approval request.";
const REASON_LIMIT: usize = 1500;
const COMMAND_LIMIT: usize = 2500;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Choice {
    Once,
    Session,
    Always,
    Deny,
}

impl Choice {
    fn parse(raw: &str) -> Option<Self> {
        Some(match raw {
            "once" => Self::Once,
            "session" => Self::Session,
            "always" => Self::Always,
            "deny" => Self::Deny,
            _ => return None,
        })
    }

    pub fn label(self, user: &str) -> String {
        let label = match self {
            Self::Once => "✅ Approved once",
            Self::Session => "✅ Approved for this session",
            Self::Always => "✅ Always approved",
            Self::Deny => "❌ Denied",
        };
        format!("{label} by <@{user}>")
    }
}

struct Pending {
    answer: oneshot::Sender<Choice>,
}

fn pending() -> &'static Mutex<HashMap<Uuid, Pending>> {
    static PENDING: OnceLock<Mutex<HashMap<Uuid, Pending>>> = OnceLock::new();
    PENDING.get_or_init(Default::default)
}

fn session_grants() -> &'static Mutex<HashSet<(String, String)>> {
    static GRANTS: OnceLock<Mutex<HashSet<(String, String)>>> = OnceLock::new();
    GRANTS.get_or_init(Default::default)
}

pub fn timeout_from(raw: Option<&str>) -> Duration {
    Duration::from_secs(
        raw.and_then(|raw| raw.trim().parse::<u64>().ok())
            .filter(|secs| *secs > 0)
            .unwrap_or(1800),
    )
}

fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn truncate(text: &str, limit: usize) -> String {
    let text = text.trim();
    if text.chars().count() <= limit {
        return text.to_owned();
    }
    let mut out: String = text.chars().take(limit).collect();
    out.push('…');
    out
}

/// omo's `approval_blocks`.
/// The gate report for one approval prompt: a `decision`, one topic per card so a later
/// identical ask is a new question, not a duplicate.
pub fn approval_report(
    id: Uuid,
    session_key: &str,
    summary: &str,
    reason: &str,
) -> crate::report_gate::Report {
    crate::report_gate::Report::new(
        format!("approval:{id}"),
        "turn_approval",
        format!("approval:{id}"),
        crate::report_gate::Salience::Decision,
        format!(
            "{}: {summary}\n{reason}",
            crate::locale::current().pick("승인 요청", "Approval request")
        ),
    )
    .with_thread(session_key.to_owned())
}

pub fn approval_blocks(id: Uuid, command: &str, reason: &str, once_only: bool) -> Value {
    let reason = escape(&truncate(reason, REASON_LIMIT));
    let command = escape(&truncate(command, COMMAND_LIMIT)).replace("```", "`\u{200b}``");
    let button = |label: &str, choice: &str, style: Option<&str>| {
        let value = format!("{PREFIX}{id}:{choice}");
        let mut button = json!({
            "type": "button",
            "text": {"type": "plain_text", "text": label},
            "action_id": value,
            "value": value,
        });
        if let Some(style) = style {
            button["style"] = json!(style);
        }
        button
    };
    let mut buttons = vec![button("Allow Once", "once", Some("primary"))];
    if !once_only {
        buttons.push(button("Allow Session", "session", Some("primary")));
        buttons.push(button("Always Allow", "always", None));
    }
    buttons.push(button("Deny", "deny", Some("danger")));
    json!([
        {"type": "section", "text": {"type": "mrkdwn", "text": format!("*Approval needed*\n{reason}")}},
        {"type": "section", "text": {"type": "mrkdwn", "text": format!("```\n{command}\n```")}},
        {"type": "actions", "block_id": format!("{PREFIX}{id}"), "elements": buttons},
    ])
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

/// Removes the pending entry when the ask ends on any path (answer, timeout, the turn being
/// dropped), and expires a card nobody answered.
struct CardGuard {
    id: Uuid,
    channel: String,
    ts: String,
    answered: bool,
}

impl Drop for CardGuard {
    fn drop(&mut self) {
        pending()
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .remove(&self.id);
        if !self.answered {
            let (channel, ts) = (self.channel.clone(), self.ts.clone());
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                let task = async move { update_card(&channel, &ts, EXPIRED_TEXT).await };
                #[cfg(test)]
                {
                    let _ = handle;
                    super::slack::spawn_carrying_test_api(task);
                }
                #[cfg(not(test))]
                handle.spawn(task);
            }
        }
    }
}

/// The approver of one Slack (or dashboard-on-Slack) session's turn.
pub struct SlackApprover {
    pub pool: SqlitePool,
    pub session_key: String,
    pub channel: String,
    pub thread: Option<String>,
    pub timeout: Duration,
}

impl SlackApprover {
    pub fn new(
        pool: SqlitePool,
        session_key: String,
        channel: String,
        thread: Option<String>,
    ) -> Self {
        Self {
            pool,
            session_key,
            channel,
            thread,
            timeout: timeout_from(crate::hub_env::var("APPROVAL_TIMEOUT_SECS").ok().as_deref()),
        }
    }
}

#[async_trait::async_trait]
impl Approver for SlackApprover {
    async fn ask(&self, frame: &Value, cwd: Option<&str>, reason: &str) -> OwnerAnswer {
        let classification = crate::effect::classify_frame(frame, cwd);
        let signature = classification.signature.clone();
        // A destructive or external request is asked every time: no earlier grant covers it.
        let destructive = crate::security::destructive_frame(frame, cwd);
        if destructive.is_none() && self.granted(&signature).await {
            return OwnerAnswer::Approve;
        }
        let engine_reason = frame
            .pointer("/params/reason")
            .and_then(Value::as_str)
            .unwrap_or(reason);
        let mut card_reason = format!(
            "{engine_reason}\neffect: {} | target: {}",
            classification.effect, classification.target
        );
        if let Some(why) = destructive {
            card_reason.push('\n');
            card_reason.push_str(&once_only_note(why));
        }
        let id = Uuid::new_v4();
        let (tx, rx) = oneshot::channel();
        pending()
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .insert(id, Pending { answer: tx });
        // An approval prompt is a `decision` report: it is always sent, and the gate records it.
        let report = approval_report(id, &self.session_key, &classification.summary, &card_reason);
        match crate::report_gate::submit(&self.pool, &report).await {
            Ok(crate::report_gate::Decision::Sent) => {}
            Ok(decision) => tracing::warn!(
                decision = decision.as_str(),
                "approval prompt sent despite the report gate"
            ),
            Err(error) => {
                tracing::warn!(%error, "approval prompt was not recorded by the report gate")
            }
        }
        let mut body = json!({
            "channel": self.channel,
            "text": format!("Approval needed: {}", truncate(&classification.summary, 200)),
            "blocks": approval_blocks(id, &classification.summary, &card_reason, destructive.is_some()),
        });
        if let Some(thread) = &self.thread {
            body["thread_ts"] = json!(thread);
        }
        let ts = match super::slack_web::post_json("chat.postMessage", &body).await {
            Ok(value) => value
                .get("ts")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            Err(error) => {
                pending()
                    .lock()
                    .unwrap_or_else(|poison| poison.into_inner())
                    .remove(&id);
                tracing::warn!(%error, "approval card was not posted; declining");
                return OwnerAnswer::Unanswered;
            }
        };
        let mut guard = CardGuard {
            id,
            channel: self.channel.clone(),
            ts,
            answered: false,
        };
        let choice = match tokio::time::timeout(self.timeout, rx).await {
            Ok(Ok(choice)) => choice,
            _ => return OwnerAnswer::Unanswered,
        };
        guard.answered = true;
        self.record(choice, signature, destructive.is_some()).await
    }
}

/// The card line that says why only a one-time approval is offered.
fn once_only_note(why: &str) -> String {
    crate::locale::text(
        &format!("⚠️ 위험하거나 외부로 나가는 작업({why})이라 이번 한 번만 승인할 수 있어요."),
        &format!("⚠️ Destructive or external ({why}): approve once only."),
    )
}

impl SlackApprover {
    /// An earlier "Allow Session" or "Always Allow" covers `signature`.
    async fn granted(&self, signature: &str) -> bool {
        session_grants()
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .contains(&(self.session_key.clone(), signature.to_owned()))
            || crate::ledger::is_allowed(&self.pool, signature)
                .await
                .unwrap_or(false)
    }

    /// Applies the owner's choice. On a once-only card a session or always choice (a stale or
    /// forged button value) approves this request only and stores nothing.
    async fn record(&self, choice: Choice, signature: String, once_only: bool) -> OwnerAnswer {
        match choice {
            Choice::Deny => OwnerAnswer::Deny,
            Choice::Once => OwnerAnswer::Approve,
            Choice::Session | Choice::Always if once_only => {
                tracing::warn!(?choice, "destructive approval: grant not stored");
                OwnerAnswer::Approve
            }
            Choice::Session => {
                session_grants()
                    .lock()
                    .unwrap_or_else(|poison| poison.into_inner())
                    .insert((self.session_key.clone(), signature));
                OwnerAnswer::Approve
            }
            Choice::Always => {
                if let Err(error) = crate::ledger::allow(&self.pool, &signature).await {
                    tracing::warn!(%error, "always-allow was not stored");
                }
                OwnerAnswer::Approve
            }
        }
    }
}

fn approval_values(payload: &Value) -> Vec<&str> {
    payload
        .get("actions")
        .and_then(Value::as_array)
        .map(|actions| {
            actions
                .iter()
                .filter_map(|action| action.get("value").and_then(Value::as_str))
                .filter(|value| value.starts_with(PREFIX))
                .collect()
        })
        .unwrap_or_default()
}

fn parse_value(value: &str) -> Option<(Uuid, Choice)> {
    let (id, choice) = value.strip_prefix(PREFIX)?.split_once(':')?;
    Some((Uuid::parse_str(id).ok()?, Choice::parse(choice)?))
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
        let _ = reqwest::Client::new()
            .post(url)
            .json(&json!({"response_type": "ephemeral", "replace_original": false, "text": NOT_AUTHORIZED}))
            .send()
            .await;
    }
    false
}

/// A `block_actions` click on one of these cards. Returns false when the payload carries no
/// card of an omo turn (the click belongs to someone else, e.g. a pane approval).
pub async fn handle_click(payload: &Value, allowed_users: &[String]) -> bool {
    let values = approval_values(payload);
    let ours: Vec<(Uuid, Choice)> = values.iter().filter_map(|v| parse_value(v)).collect();
    let known = {
        let pending = pending()
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        ours.iter().any(|(id, _)| pending.contains_key(id))
    };
    if ours.is_empty() || (!known && payload.pointer("/ferryx/sessionId").is_some()) {
        return false;
    }
    let (user, channel, ts) = click_origin(payload);
    if !known {
        // omo: an unknown or expired request id clears the stale card.
        if !channel.is_empty() && !ts.is_empty() {
            update_card(&channel, &ts, stale_approval()).await;
        }
        return true;
    }
    if !click_allowed(payload, user, allowed_users).await {
        return true;
    }
    for (id, choice) in ours {
        let entry = pending()
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .remove(&id);
        if let Some(entry) = entry {
            if entry.answer.send(choice).is_ok() && !channel.is_empty() && !ts.is_empty() {
                update_card(&channel, &ts, &choice.label(user)).await;
            }
            break;
        }
    }
    true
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cards_carry_omo_values_and_escape_text() {
        let id = Uuid::nil();
        let blocks = approval_blocks(id, "rm -rf <x> ```", "why & how", false);
        let elements = blocks[2]["elements"].as_array().unwrap();
        let values: Vec<&str> = elements
            .iter()
            .map(|e| e["value"].as_str().unwrap())
            .collect();
        assert_eq!(
            values,
            vec![
                format!("{PREFIX}{id}:once"),
                format!("{PREFIX}{id}:session"),
                format!("{PREFIX}{id}:always"),
                format!("{PREFIX}{id}:deny"),
            ]
        );
        assert!(blocks[0]["text"]["text"]
            .as_str()
            .unwrap()
            .contains("why &amp; how"));
        assert!(blocks[1]["text"]["text"]
            .as_str()
            .unwrap()
            .contains("&lt;x&gt;"));
        assert_eq!(
            Choice::Session.label("U1"),
            "✅ Approved for this session by <@U1>"
        );
        assert_eq!(timeout_from(None), Duration::from_secs(1800));
        assert_eq!(timeout_from(Some("5")), Duration::from_secs(5));
        assert!(parse_value(&format!("{PREFIX}{id}:bogus")).is_none());
    }

    fn buttons(blocks: &Value) -> Vec<Choice> {
        let elements = blocks[2]["elements"].as_array().unwrap();
        let values = elements.iter().map(|e| e["value"].as_str().unwrap());
        values.map(|v| parse_value(v).unwrap().1).collect()
    }

    #[tokio::test]
    async fn destructive_requests_offer_only_once_or_deny_and_store_no_grant() {
        let id = Uuid::nil();
        assert_eq!(
            buttons(&approval_blocks(id, "gh auth logout", "why", true)),
            [Choice::Once, Choice::Deny]
        );
        let full = buttons(&approval_blocks(id, "git push", "why", false));
        assert_eq!(full.len(), 4);
        let pool = crate::storage::memory().await.unwrap();
        let approver = SlackApprover {
            pool: pool.clone(),
            session_key: format!("slack:once-only:{}", Uuid::new_v4()),
            channel: "C1".into(),
            thread: None,
            timeout: Duration::from_secs(1),
        };
        let logout = "unknown:gh:/repo|gh auth logout".to_owned();
        for choice in [Choice::Session, Choice::Always] {
            assert_eq!(
                approver.record(choice, logout.clone(), true).await,
                OwnerAnswer::Approve
            );
        }
        // Nothing covers the next logout.
        assert!(!approver.granted(&logout).await);
        let stored: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM approval_allowlist")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(stored, 0);
        // Non-destructive grants are unchanged.
        let push = "vcs_remote:git push:/repo".to_owned();
        approver.record(Choice::Session, push.clone(), false).await;
        assert!(approver.granted(&push).await);
        let fetch = "vcs_remote:git fetch:/repo".to_owned();
        approver.record(Choice::Always, fetch.clone(), false).await;
        assert!(crate::ledger::is_allowed(&pool, &fetch).await.unwrap());
        let denied = approver.record(Choice::Deny, logout, true).await;
        assert_eq!(denied, OwnerAnswer::Deny);
    }

    #[test]
    fn approval_prompts_are_decisions_that_are_always_sent() {
        let report = approval_report(
            Uuid::new_v4(),
            "slack:D1",
            "git push origin main",
            "push the branch\neffect: external_send | target: origin",
        );
        assert_eq!(report.salience, crate::report_gate::Salience::Decision);
        assert!(
            report.body.starts_with("승인 요청: git push origin main\n"),
            "{}",
            report.body
        );
        crate::locale::with(crate::locale::OwnerLocale::english_utc(), || {
            let english = approval_report(Uuid::new_v4(), "slack:D1", "git push", "why");
            assert_eq!(english.body, "Approval request: git push\nwhy");
            assert_eq!(stale_approval(), STALE_APPROVAL_EN);
        });
        assert_eq!(stale_approval(), STALE_APPROVAL);
        assert_eq!(
            crate::report_gate::decide(&report, None, None, false),
            crate::report_gate::Decision::Sent
        );
    }
}
