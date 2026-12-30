//! Slack in the adapter table: its posting, its Socket Mode connection with what runs beside it
//! (turns, missed-message backfill, outbox sweeps), inbound events, edits and files.
#[cfg(feature = "hub-slack")]
use std::sync::Arc;

use async_trait::async_trait;
use serde_json::Value;
use sqlx::SqlitePool;

use super::adapter::{
    Abilities, Attachment, Capabilities, ChannelAdapter, ChannelHealth, Delivery, DeliveryError,
    HealthProbe, LengthUnit, ListenContext, Listener, Received, ScopeOwner, Secret,
};
use super::intake::Incoming;
use super::reply::PostedMessage;
use super::session::SessionKey;
use super::slack::{
    approval_blocks, deliver_omo, finish_outbox_post, outbox_chunks, post_chunk, publish_posted,
    SlackSend,
};
#[cfg(feature = "hub-slack")]
use crate::agent_control::AgentControl;
use crate::config::{normalize_slack_home, slack_owner_from, HubConfig};
#[cfg(feature = "hub-slack")]
use crate::error::HubError;
use crate::error::Result;
use crate::sessions::watch::ApprovalCard;
use crate::supervisor::scope::ConversationScope;
use crate::supervisor::ChannelProvider;

/// Its keys in the hub config file.
const OWNER_KEY: &str = "ownerSlackId";
const HOME_KEY: &str = "slackHomeChannel";

fn slack_health(
    running: bool,
    configured: bool,
    socket: crate::chat::slack::SocketModeStatus,
) -> ChannelHealth {
    let mut health = ChannelHealth {
        configured,
        ..ChannelHealth::default()
    };
    if running && configured && !socket.connected {
        health
            .problems
            .push("slack socket mode is not connected".to_owned());
    }
    health.state = serde_json::Map::from_iter([
        ("running".to_owned(), socket.running.into()),
        ("connected".to_owned(), socket.connected.into()),
        ("connects".to_owned(), socket.connects.into()),
        ("last_error".to_owned(), socket.last_error.into()),
    ]);
    health
}

/// A turn the owner's request stored for this adapter.
#[cfg(feature = "hub-slack")]
#[derive(serde::Deserialize)]
#[serde(rename_all = "snake_case")]
enum SlackTurn {
    Slack(Box<super::slack_turn::Admitted>),
    Dashboard(super::slack_supervisor::DashboardTurn),
}

pub struct SlackChannel;

#[async_trait]
impl ChannelAdapter for SlackChannel {
    fn provider(&self) -> ChannelProvider {
        crate::chat::slack::PROVIDER
    }

    #[cfg(feature = "hub-slack")]
    async fn resume(&self, pool: &SqlitePool, _: Arc<dyn AgentControl>, data: Value) {
        match serde_json::from_value::<SlackTurn>(data) {
            Ok(SlackTurn::Slack(admitted)) => super::slack_turn::resume(pool, *admitted).await,
            Ok(SlackTurn::Dashboard(turn)) => {
                super::slack_supervisor::run_dashboard(
                    pool,
                    &turn.key,
                    &turn.request_id,
                    &turn.text,
                )
                .await;
            }
            Err(error) => tracing::error!(%error, "a stored Slack turn is unreadable"),
        }
    }

    #[cfg(feature = "hub-slack")]
    fn can_resume(&self) -> bool {
        super::slack_turn::installed().is_some()
    }

    fn shows_dashboard_sessions(&self) -> bool {
        true
    }

    fn available(&self) -> bool {
        cfg!(feature = "hub-slack")
    }

    fn abilities(&self) -> Abilities {
        Abilities {
            buttons: true,
            max_text: 3900,
            unit: LengthUnit::Bytes,
        }
    }

    fn label(&self) -> (&'static str, &'static str) {
        ("슬랙", "Slack")
    }

    fn secrets(&self) -> &'static [Secret] {
        &[
            Secret {
                names: &["SLACK_APP_TOKEN"],
                file: "slack-app-token",
                prefix: "xapp-",
            },
            Secret {
                names: &["SLACK_BOT_TOKEN"],
                file: "slack-bot-token",
                prefix: "xoxb-",
            },
        ]
    }

    fn apply_env(&self, config: &mut HubConfig, lookup: &dyn Fn(&str) -> Option<String>) {
        if let Some(id) = lookup("FERRYX_HUB_SLACK_OWNER") {
            config.set_setting(OWNER_KEY, Some(id));
        }
        if self
            .configured_owner(config)
            .is_none_or(|id| id.trim().is_empty())
        {
            let allowed = lookup("SLACK_ALLOWED_USERS");
            config.set_setting(OWNER_KEY, slack_owner_from(allowed.as_deref()));
        }
        // A blank variable leaves the file alone.
        if let Some(channel) = lookup("SLACK_HOME_CHANNEL")
            .as_deref()
            .and_then(normalize_slack_home)
        {
            config.set_setting(HOME_KEY, Some(channel));
        }
    }

    fn owner_variable(&self) -> &'static str {
        "FERRYX_HUB_SLACK_OWNER"
    }

    fn owner_hint(&self) -> String {
        "set FERRYX_HUB_SLACK_OWNER (or SLACK_ALLOWED_USERS, or ownerSlackId in the hub config file) to the owner's Slack user id".to_owned()
    }

    async fn health(&self, _probe: &HealthProbe<'_>) -> ChannelHealth {
        #[cfg(feature = "hub-slack")]
        let (configured, socket) = (
            crate::config::configured_secret("SLACK_APP_TOKEN").is_some(),
            crate::chat::slack::socket_mode_status(),
        );
        #[cfg(not(feature = "hub-slack"))]
        let (configured, socket) = (false, crate::chat::slack::SocketModeState::new().snapshot());
        slack_health(_probe.running, configured, socket)
    }

    async fn owner_lead(&self, pool: &SqlitePool, owner: &str) -> Option<String> {
        crate::chat::slack_lead::resolve_owner_dm(pool, owner).await
    }

    async fn report_target(&self, pool: &SqlitePool, lead: &SessionKey) -> Option<SessionKey> {
        crate::chat::slack_lead::report_target(pool, lead).await
    }

    #[cfg(feature = "hub-slack")]
    async fn thread_messages(&self, chat: &str, thread: &str) -> Result<Vec<(String, String)>> {
        let value = crate::chat::slack_web::post_form(
            "conversations.replies",
            &[("channel", chat), ("ts", thread), ("limit", "200")],
        )
        .await?;
        Ok(value
            .get("messages")
            .and_then(serde_json::Value::as_array)
            .map(|messages| {
                messages
                    .iter()
                    .filter_map(|message| {
                        let ts = message.get("ts")?.as_str()?.to_owned();
                        let text = message.get("text")?.as_str()?.to_owned();
                        Some((ts, text))
                    })
                    .collect()
            })
            .unwrap_or_default())
    }

    fn scope_owner(&self, scope: &ConversationScope) -> Option<ScopeOwner> {
        scope
            .channel_key
            .starts_with("slack:")
            .then_some(ScopeOwner::LiveTurn)
    }

    fn is_direct(&self, chat: &str) -> bool {
        chat.starts_with('D')
    }

    /// Slack names direct-message conversations `D...`.
    fn is_private(&self, chat: &str) -> bool {
        chat.starts_with('D')
    }

    /// Slack names channels `C...` and private channels and group DMs `G...`.
    fn is_shared(&self, chat: &str) -> bool {
        chat.starts_with('C') || chat.starts_with('G')
    }

    fn attaches_tables(&self) -> bool {
        true
    }

    fn configured_owner<'a>(&self, config: &'a HubConfig) -> Option<&'a str> {
        config.setting(OWNER_KEY)
    }

    fn has_home_channel(&self) -> bool {
        true
    }

    fn home_channel(&self, config: &HubConfig) -> Option<String> {
        config.setting(HOME_KEY).and_then(normalize_slack_home)
    }

    async fn settle_home(&self, config: &mut HubConfig, pool: &SqlitePool) -> Result<()> {
        // The file and SLACK_HOME_CHANNEL already won in HubConfig::load. The import fills
        // the channel only when neither of those set one.
        let channel = match self.home_channel(config) {
            Some(channel) => Some(channel),
            None => self.imported_home(pool).await?,
        };
        if channel.is_some() {
            config.set_setting(HOME_KEY, channel);
        }
        Ok(())
    }

    async fn imported_home(&self, pool: &SqlitePool) -> Result<Option<String>> {
        crate::archive::imported_slack_home(pool).await
    }

    fn cron_target(&self, rest: &str) -> Option<(String, Option<String>)> {
        let (chat, thread) = match rest.split_once(':') {
            Some((chat, thread)) if !thread.trim().is_empty() => {
                (chat, Some(thread.trim().to_owned()))
            }
            _ => (rest, None),
        };
        let chat = chat.trim().trim_start_matches('#').to_owned();
        (!chat.is_empty()).then_some((chat, thread))
    }

    fn takes_payload_home(&self) -> bool {
        true
    }

    fn delivers_through_outbox(&self) -> bool {
        true
    }

    fn capabilities(&self) -> Capabilities {
        let built = self.available();
        Capabilities {
            edit: built,
            upload: built,
            download: built,
            typing: false,
        }
    }

    async fn connect(&self, context: &ListenContext) -> Option<Listener> {
        #[cfg(feature = "hub-slack")]
        {
            connection(context).await
        }
        #[cfg(not(feature = "hub-slack"))]
        {
            let _ = context;
            None
        }
    }

    /// A Socket Mode envelope or its `event`.
    fn receive(&self, event: &Value) -> Vec<Received> {
        let event = event.pointer("/payload/event").unwrap_or(event);
        let field = |key: &str| event.get(key).and_then(Value::as_str);
        if field("type") != Some("message") {
            return Vec::new();
        }
        let (Some(chat), Some(id)) = (field("channel"), field("ts")) else {
            return Vec::new();
        };
        let attachments = event
            .get("files")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|file| {
                let field = |key: &str| file.get(key).and_then(Value::as_str);
                Some(Attachment {
                    id: field("id")?.to_owned(),
                    name: field("name").unwrap_or("file").to_owned(),
                    url: field("url_private_download")
                        .or_else(|| field("url_private"))
                        .map(str::to_owned),
                })
            })
            .collect();
        let thread = field("thread_ts").map(str::to_owned);
        vec![Received {
            message: Incoming {
                chat: chat.to_owned(),
                message_id: id.to_owned(),
                sender: field("user").unwrap_or_default().to_owned(),
                sender_is_bot: field("bot_id").is_some(),
                private: field("channel_type") == Some("im"),
                text: field("text").unwrap_or_default().to_owned(),
                reply_to: thread.clone(),
                forwarded_from: None,
            },
            thread,
            attachments,
        }]
    }

    async fn deliver(&self, chat: &str, thread: Option<&str>, text: &str) -> Result<bool> {
        #[cfg(feature = "hub-slack")]
        {
            super::slack::deliver(chat, thread, text).await
        }
        #[cfg(not(feature = "hub-slack"))]
        {
            let _ = (chat, thread, text);
            Ok(false)
        }
    }

    async fn post_line(&self, chat: &str, thread: Option<&str>, text: &str) -> Result<bool> {
        #[cfg(feature = "hub-slack")]
        {
            let mut body = serde_json::json!({"channel": chat, "text": text});
            if let Some(thread) = thread {
                body["thread_ts"] = serde_json::json!(thread);
            }
            super::slack::call_method("chat.postMessage", body).await
        }
        #[cfg(not(feature = "hub-slack"))]
        {
            let _ = (chat, thread, text);
            Ok(false)
        }
    }

    async fn edit(&self, chat: &str, message_id: &str, text: &str) -> Delivery<bool> {
        #[cfg(feature = "hub-slack")]
        {
            if !crate::holder::is_holder_now() || super::slack::bot_token().is_none() {
                return Ok(false);
            }
            super::slack_web::update_message(chat, message_id, text).await?;
            Ok(true)
        }
        #[cfg(not(feature = "hub-slack"))]
        {
            let _ = (chat, message_id, text);
            Err(DeliveryError::Unsupported("edit a message"))
        }
    }

    async fn upload(
        &self,
        chat: &str,
        thread: Option<&str>,
        name: &str,
        bytes: Vec<u8>,
    ) -> Delivery<bool> {
        #[cfg(feature = "hub-slack")]
        {
            Ok(super::slack::upload_external(chat, thread, name, bytes, name).await?)
        }
        #[cfg(not(feature = "hub-slack"))]
        {
            let _ = (chat, thread, name, bytes);
            Err(DeliveryError::Unsupported("send a file"))
        }
    }

    async fn download(&self, attachment: &Attachment) -> Delivery<Vec<u8>> {
        #[cfg(feature = "hub-slack")]
        {
            let url = attachment.url.as_deref().ok_or_else(|| {
                DeliveryError::Permanent(HubError::message("the slack file has no URL"))
            })?;
            if !super::slack::file_host_allowed(url) {
                return Err(DeliveryError::Permanent(HubError::message(
                    "slack file host is not slack or loopback",
                )));
            }
            super::slack::refuse_live_endpoint(url)?;
            let token = super::slack::bot_token()
                .ok_or_else(|| HubError::config("SLACK_BOT_TOKEN is not set"))?;
            let failed = |error: reqwest::Error| HubError::message(error.to_string());
            let response = super::slack::http_client(url)
                .get(url)
                .bearer_auth(token)
                .timeout(std::time::Duration::from_secs(60))
                .send()
                .await
                .map_err(failed)?;
            if !response.status().is_success() {
                return Err(DeliveryError::Retryable(HubError::message(format!(
                    "slack file download failed: {}",
                    response.status()
                ))));
            }
            Ok(response.bytes().await.map_err(failed)?.to_vec())
        }
        #[cfg(not(feature = "hub-slack"))]
        {
            let _ = attachment;
            Err(DeliveryError::Unsupported("read a file"))
        }
    }

    fn split(&self, text: &str, card: bool) -> Vec<String> {
        if card {
            vec![text.to_owned()]
        } else {
            outbox_chunks(text)
        }
    }

    fn posts_in_parts(&self) -> bool {
        false
    }

    async fn send(&self, session: &SessionKey, text: &str) -> Result<Option<PostedMessage>> {
        publish_posted(session, text).await
    }

    async fn send_part(
        &self,
        session: &SessionKey,
        part: &str,
        buttons: Option<Value>,
    ) -> SlackSend {
        post_chunk(session, part, buttons).await
    }

    async fn reply(&self, channel: &str, message_id: &str, text: &str) -> Result<()> {
        deliver_omo(channel, Some(message_id), text).await.map(drop)
    }

    fn buttons(&self, text: &str, card: &ApprovalCard) -> Option<Value> {
        approval_blocks(text, card)
    }

    /// The voice reply and table images, and, for what the hub posted on its own (notices,
    /// alerts, reports), a mirror into the conversation as context. The supervisor's own turn
    /// replies are already there.
    async fn delivered(
        &self,
        pool: &sqlx::SqlitePool,
        id: i64,
        session: &SessionKey,
        posted: &PostedMessage,
        plain: bool,
    ) {
        let mirrored: Result<()> = async {
            let text: String = sqlx::query_scalar("SELECT text FROM chat_outbox WHERE id = ?")
                .bind(id)
                .fetch_one(pool)
                .await?;
            finish_outbox_post(session, &text, plain).await;
            let turn_reply: bool = sqlx::query_scalar(
                "SELECT direct OR EXISTS(SELECT 1 FROM report_delivery_parts p
                    WHERE p.outbox_id = chat_outbox.id
                      AND json_extract(p.report_json, '$.source') IN ('slack_turn', 'kibitzer'))
                   FROM chat_outbox WHERE id = ?",
            )
            .bind(id)
            .fetch_one(pool)
            .await?;
            if !turn_reply {
                crate::mirror::mirror_hub_delivery(
                    pool,
                    &session.platform,
                    &posted.channel,
                    session.thread_id.as_deref(),
                    (!session.user_id.is_empty()).then_some(session.user_id.as_str()),
                    &text,
                    "hub:outbox",
                )
                .await?;
            }
            Ok(())
        }
        .await;
        if let Err(error) = mirrored {
            tracing::warn!(%error, outbox_id = id, channel = %posted.channel, "hub outbox delivery was not mirrored to session");
        }
    }
}

/// Withdraws the turn config this connection installed.
#[cfg(feature = "hub-slack")]
struct InstalledTurns(std::sync::Arc<super::slack_turn::SlackTurnConfig>);

#[cfg(feature = "hub-slack")]
impl Drop for InstalledTurns {
    fn drop(&mut self) {
        super::slack_turn::clear_if(&self.0);
    }
}

/// Whether this generation runs Slack turns: not beside a supervisor pane, and not turned off.
#[cfg(feature = "hub-slack")]
fn turns_enabled(config: &HubConfig) -> bool {
    !config.supervisor_pane
        && !matches!(
            crate::hub_env::var("FERRYX_HUB_SLACK_TURNS")
                .ok()
                .as_deref()
                .map(str::trim),
            Some("0" | "off" | "false" | "no")
        )
}

/// The Socket Mode connection when an app token is configured, and beside it the turns, the
/// missed-message backfill and the outbox sweeps. `None` when there is neither.
#[cfg(feature = "hub-slack")]
async fn connection(context: &ListenContext) -> Option<Listener> {
    let app = crate::config::configured_secret("SLACK_APP_TOKEN").is_some();
    let mut beside: Vec<std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>> =
        Vec::new();
    let mut installed: Option<Box<dyn std::any::Any + Send + Sync>> = None;
    if turns_enabled(&context.config) {
        let owner = SlackChannel
            .configured_owner(&context.config)
            .map(str::to_owned);
        // from_env reads the hub env file and creates the Slack workspace root.
        let read = crate::running_bot::spawn_blocking(move || {
            super::slack_turn::SlackTurnConfig::from_env(owner.as_deref())
        })
        .await;
        match read {
            Ok(config) => {
                let config = super::slack_turn::install(config);
                tracing::info!("slack turn path is armed");
                installed = Some(Box::new(InstalledTurns(config.clone())));
                let pool = context.pool.clone();
                beside.push(Box::pin(async move {
                    // omo's startup sweep: claims a restart left pending are never re-run.
                    match super::report_claims::recover_stale(&pool).await {
                        Ok(0) => {}
                        Ok(swept) => {
                            tracing::info!(swept, "stale report claims marked unmeasurable")
                        }
                        Err(error) => {
                            tracing::warn!(%error, "stale report claims were not swept")
                        }
                    }
                    super::slack_turn::serve_slack_delivery(pool).await;
                }));
                // Sessions of people and channels this bot no longer admits end now: their
                // admission is read only here, when the bot starts.
                match crate::supervisor::messages::installed() {
                    Some(route) => {
                        if let Err(error) =
                            super::slack_turn::retire_removed(route.sessions(), &config).await
                        {
                            tracing::warn!(%error, "the sessions of removed slack people and channels were not retired; their tools already refuse them");
                        }
                    }
                    None => tracing::info!(
                        "the supervisor's message route is not running; the sessions of removed slack people and channels stay until the bot starts beside it, and their tools refuse them meanwhile"
                    ),
                }
                if app {
                    // omo's missed-message backfill: answer what arrived while the hub was
                    // down, then reconcile every few minutes. It reads with the bot token.
                    let pool = context.pool.clone();
                    beside.push(Box::pin(async move {
                        crate::chat_gate::gate()
                            .supervise(
                                || vec![crate::secret_from_env("SLACK_BOT_TOKEN")],
                                || super::slack_backfill::run_forever(config.clone(), pool.clone()),
                            )
                            .await;
                    }));
                }
            }
            Err(error) => {
                tracing::warn!(%error, "the slack turn config was not read; slack turns stay off")
            }
        }
    }
    if !app && installed.is_none() {
        return None;
    }
    let context = context.clone();
    Some(Listener {
        tokens: Box::new(|| {
            vec![
                crate::secret_from_env("SLACK_APP_TOKEN"),
                crate::secret_from_env("SLACK_BOT_TOKEN"),
            ]
        }),
        run: Box::new(move || {
            let context = context.clone();
            Box::pin(async move {
                let owner = SlackChannel
                    .configured_owner(&context.config)
                    .unwrap_or_default()
                    .to_owned();
                let ended = super::slack::connect_socket_mode(move |text| {
                    let context = context.clone();
                    let owner = owner.clone();
                    async move {
                        if let Err(error) = super::slack::apply_frame_with(
                            &text,
                            &owner,
                            &context.meta_session_id,
                            &context.profiles,
                            context.control.as_ref(),
                            Some(&context.pool),
                            crate::hub_env::var("SLACK_BOT_USER_ID").ok().as_deref(),
                        )
                        .await
                        {
                            tracing::warn!(%error, "slack frame was not applied");
                        }
                    }
                })
                .await;
                if let Err(error) = ended {
                    tracing::warn!(%error, "slack socket mode stopped");
                }
            })
        }),
        beside,
        installed,
    })
}

#[cfg(test)]
mod health_tests {
    use super::*;

    #[test]
    fn a_configured_app_without_a_socket_is_a_problem_only_while_the_hub_runs() {
        let socket = |connected| crate::chat::slack::SocketModeStatus {
            running: true,
            connected,
            connects: u64::from(connected),
            last_error: None,
        };
        assert_eq!(slack_health(true, true, socket(false)).problems.len(), 1);
        assert!(slack_health(true, true, socket(true)).problems.is_empty());
        assert!(slack_health(false, true, socket(false)).problems.is_empty());
        let off = slack_health(true, false, socket(false));
        assert!(off.problems.is_empty() && !off.configured);
        assert_eq!(off.state["connects"], 0);
    }
}
