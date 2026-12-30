//! Telegram as an owner chat (plan todo 13). The live connection is compiled only with
//! `hub-telegram`; parsing, routing and the work tools are always built.
//!
//! - **Token.** `FERRYX_HUB_TELEGRAM_TOKEN` (or `_FILE`, or `secrets/telegram-bot-token` in the
//!   bot's home) through [`crate::config::secret_from_env`]. It is never stored in
//!   the database and never logged: every Bot API URL carries it, so transport errors are
//!   reported without their URL.
//! - **Owner.** `FERRYX_HUB_TELEGRAM_OWNER` or `ownerTelegramId`: a numeric user id. Only that
//!   user's messages in a private chat are handled; anything else (a group, a channel, another
//!   user, a bot) is ignored and logged at debug, and nothing is ever sent back to it.
//! - **Long polling only.** `getUpdates` with `offset`, `timeout=50` and
//!   `allowed_updates=["message","callback_query"]`; no webhook and no public endpoint. The
//!   next offset is written to `hub_meta.telegram_update_offset` only once every owner message
//!   of the batch is carried out or stored by the supervisor's message route. A crash before
//!   that replays the batch, where the route answers a stored message id as the same message.
//!   HTTP 409 (another poller or a webhook holds the bot) backs off and warns; the hub keeps
//!   running.
//! - **Message ids.** Each bot numbers a chat's messages itself, so a stored message id names
//!   its bot ([`message_ref`]) and an update keeps the bot it was fetched for. A notice an older
//!   build stored by its number alone takes a reply only when the message replied to is that
//!   notice ([`unnamed_notices`]).
//! - **Conversation.** An owner message is one of his direct commands, carried out at once, or
//!   is submitted to the supervisor's message route as his own message
//!   ([`super::intake::to_supervisor`]); it runs in his default pane session, which posts the
//!   reply to this chat through `chat_outbox`. A reply to a notice goes to that notice's pane.
//! - **Delivery.** Replies go through `chat_outbox` with `platform = 'telegram'` and are posted
//!   at once; [`drain_outbox`] posts every other due Telegram row (system-turn reports, digests,
//!   rows a failed post left behind) every few seconds instead of waiting for the two-minute
//!   outbox retry. A message longer than 4096 UTF-16 units is split.
//!   A split message records each part it posted in the outbox row (`send_chunks_*`, as Slack
//!   does), so a retry resumes at the first part not yet sent instead of repeating part 1.
//! - **Forwarded messages.** A message the owner forwards was written by someone else. It runs
//!   as a quoted, read-only turn (`owner_authored = false`): the engine sees it marked as
//!   quoted, and its work tools only read and report status. It never starts work, hands over,
//!   pauses or resumes a session, answers a question or a pane.
//! - **Approvals.** An approval notice carries an inline keyboard whose `callback_data` is
//!   `ap:<prompt_id>:<index>:<revision tag>` (at most 64 bytes; a longer one is refused and the
//!   notice goes out as text). The pane and screen revision it answers are remembered in
//!   `hub_meta` under `telegram_approval:<prompt_id>`; a click whose revision tag is not the
//!   remembered revision's is refused, so an old button never answers a newer screen. The
//!   owner's click runs [`super::approval::answer_op`] and is acknowledged with
//!   `answerCallbackQuery`.
use std::borrow::Cow;
use std::sync::Arc;

use async_trait::async_trait;
use serde_json::{json, Value};
use sqlx::SqlitePool;

use super::adapter::{
    Abilities, Attachment, Capabilities, ChannelAdapter, ChannelHealth, Delivery, DeliveryError,
    HealthProbe, LengthUnit, ListenContext, Listener, Received, ScopeOwner, Secret,
};
use super::approval::{answer_op, ApprovalClick};
use super::intake::{intake, Incoming, Intake};
use super::owner_turn;
use super::reply::PostedMessage;
use super::session::SessionKey;
use super::slack::SlackSend;
use crate::agent_control::AgentControl;
use crate::config::{telegram_owner_from, HubConfig};
use crate::error::{HubError, Result};
use crate::sessions::watch::ApprovalCard;
use crate::supervisor::app_work::OwnerChannel;
#[cfg(feature = "hub-telegram")]
use crate::supervisor::obligations;
use crate::supervisor::scope::ConversationScope;
use crate::supervisor::ChannelProvider;

pub const PLATFORM: &str = "telegram";

/// The owner's key in the hub config file.
const CONFIG_OWNER_KEY: &str = "ownerTelegramId";

fn telegram_health(
    running: bool,
    token: bool,
    owner: bool,
    status: ConnectorStatus,
    held: i64,
) -> ChannelHealth {
    let mut health = ChannelHealth {
        configured: token,
        ..ChannelHealth::default()
    };
    if running && token && !owner {
        health.problems.push(format!(
            "telegram has a bot token but no owner: set {OWNER_KEY} (ferryx hub telegram set-owner <id>)"
        ));
    }
    if running && token {
        if let Some(hint) = &status.conflict {
            health.problems.push(format!("telegram: {hint}"));
        }
    }
    if held > 0 {
        health.warnings.push(format!(
            "{held} Telegram message(s) may not have been delivered: Telegram did not confirm them, so they are held and never resent"
        ));
    }
    health.state = serde_json::Map::from_iter([
        ("owner".to_owned(), owner.into()),
        ("running".to_owned(), status.running.into()),
        ("polling".to_owned(), status.polling.into()),
        ("conflict".to_owned(), status.conflict.into()),
        ("last_error".to_owned(), status.last_error.into()),
        ("uncertain_outbox".to_owned(), held.into()),
    ]);
    health
}

/// This messenger as a source of work.
pub const PROVIDER: ChannelProvider = ChannelProvider::messenger(PLATFORM);
/// The secret name of the bot token.
pub const TOKEN_KEY: &str = "FERRYX_HUB_TELEGRAM_TOKEN";
/// The setting name of the owner's numeric user id.
pub const OWNER_KEY: &str = "FERRYX_HUB_TELEGRAM_OWNER";
/// `hub_meta` key of the next `getUpdates` offset.
pub const OFFSET_KEY: &str = "telegram_update_offset";
/// `hub_meta` key of when the offset was last stored.
pub const OFFSET_AT_KEY: &str = "telegram_update_offset_at";
/// `hub_meta` key of the user id of the bot whose updates the offset numbers.
pub const OFFSET_BOT_KEY: &str = "telegram_update_offset_bot";
/// An offset stored longer ago than this is not sent: Telegram may restart `update_id` from a
/// random value after a week without updates, so an older offset could confirm away every new
/// update. Within six days the numbering cannot have restarted, so a hub that was off for a
/// few days still resumes after the last update it handled instead of taking whatever
/// Telegram kept (it keeps updates for 24 hours).
pub const OFFSET_FRESH_HOURS: i64 = 6 * 24;
/// `sendMessage` text limit, counted in UTF-16 code units as Telegram counts it.
pub const MESSAGE_LIMIT: usize = 4096;
/// `callback_data` limit in bytes.
pub const CALLBACK_DATA_LIMIT: usize = 64;
/// How far apart Telegram's clock and this machine's may be when a message's date is compared
/// with the times the outbox recorded.
const CLOCK_SKEW: chrono::Duration = chrono::Duration::minutes(5);
/// The most updates one `getUpdates` returns.
pub const UPDATES_BATCH: i64 = 100;
/// Long-poll wait of one `getUpdates`, in seconds.
pub const POLL_TIMEOUT_SECONDS: u64 = 50;
pub const ALLOWED_UPDATES: [&str; 2] = ["message", "callback_query"];
const ADAPTER: TelegramAdapter = TelegramAdapter;
const CHANNEL_PREFIX: &str = "telegram:";
const APPROVAL_PREFIX: &str = "telegram_approval:";
const CALLBACK_PREFIX: &str = "ap:";
/// A remembered approval prompt older than this is dropped ([`prune_cards`]).
const CARD_RETENTION_DAYS: i64 = 7;
/// How old a queued Telegram row must be before [`drain_outbox`] takes it, so the writer's own
/// first post normally wins (the send claim keeps a race from posting twice either way).
const DRAIN_SETTLE: chrono::Duration = chrono::Duration::seconds(3);
/// How often [`drain_outbox`] runs while the connector is up.
const DRAIN_EVERY: std::time::Duration = std::time::Duration::from_secs(5);
/// The hint `hub status` shows while Telegram answers `getUpdates` with HTTP 409.
pub const CONFLICT_HINT: &str = "another Telegram poller or a webhook holds this bot's updates: stop the other poller, or if a webhook is set remove it with the Bot API's deleteWebhook method (Ferryx uses long polling only)";

/// What `hub status` and the app show about the connector. No token, no message text.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
pub struct ConnectorStatus {
    /// The connector task (poller and outbox drain) is alive.
    pub running: bool,
    /// The last `getUpdates` answered.
    pub polling: bool,
    /// [`CONFLICT_HINT`] while the last poll was refused with HTTP 409.
    pub conflict: Option<String>,
    /// Why the last poll failed, when it did (never carries the request URL or the token).
    pub last_error: Option<String>,
}

/// The process's connector state, written by [`Telegram::poll_forever`] and [`Telegram::serve`].
pub struct ConnectorState {
    running: std::sync::atomic::AtomicBool,
    detail: std::sync::Mutex<ConnectorStatus>,
}

impl ConnectorState {
    pub const fn new() -> Self {
        Self {
            running: std::sync::atomic::AtomicBool::new(false),
            detail: std::sync::Mutex::new(ConnectorStatus {
                running: false,
                polling: false,
                conflict: None,
                last_error: None,
            }),
        }
    }

    pub fn snapshot(&self) -> ConnectorStatus {
        let mut status = self
            .detail
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        status.running = self.running.load(std::sync::atomic::Ordering::SeqCst);
        status
    }

    fn update(&self, change: impl FnOnce(&mut ConnectorStatus)) {
        change(
            &mut self
                .detail
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
    }

    /// A poll answered: no conflict and no error any more.
    pub fn polled(&self) {
        self.update(|status| {
            status.polling = true;
            status.conflict = None;
            status.last_error = None;
        });
    }

    /// Telegram refused the poll with HTTP 409.
    pub fn conflicted(&self) {
        self.update(|status| {
            status.polling = false;
            status.conflict = Some(CONFLICT_HINT.to_owned());
            status.last_error = None;
        });
    }

    /// The poll failed for another reason (or no token resolves any more).
    pub fn failed(&self, error: &str) {
        self.update(|status| {
            status.polling = false;
            status.conflict = None;
            status.last_error = Some(error.chars().take(300).collect());
        });
    }

    /// Marks the connector running until the returned guard drops (the task ends or is
    /// aborted with its hub generation).
    pub fn enter(&'static self) -> RunningGuard {
        self.mark_running();
        RunningGuard(RunningGuardState::Static(self))
    }

    #[cfg(feature = "hub-telegram")]
    fn enter_arc(self: &Arc<Self>) -> RunningGuard {
        self.mark_running();
        RunningGuard(RunningGuardState::Shared(Arc::clone(self)))
    }

    fn mark_running(&self) {
        self.running
            .store(true, std::sync::atomic::Ordering::SeqCst);
        self.update(|status| *status = ConnectorStatus::default());
    }
}

impl Default for ConnectorState {
    fn default() -> Self {
        Self::new()
    }
}

enum RunningGuardState {
    Static(&'static ConnectorState),
    #[cfg(feature = "hub-telegram")]
    Shared(Arc<ConnectorState>),
}

impl RunningGuardState {
    fn state(&self) -> &ConnectorState {
        match self {
            Self::Static(state) => state,
            #[cfg(feature = "hub-telegram")]
            Self::Shared(state) => state,
        }
    }
}

/// Clears [`ConnectorState`]'s running flag on drop.
pub struct RunningGuard(RunningGuardState);

impl Drop for RunningGuard {
    fn drop(&mut self) {
        let state = self.0.state();
        state
            .running
            .store(false, std::sync::atomic::Ordering::SeqCst);
        state.update(|status| status.polling = false);
    }
}

static CONNECTOR: crate::running_bot::BotSlot<Arc<ConnectorState>> =
    crate::running_bot::BotSlot::new();

#[cfg(feature = "hub-telegram")]
fn connector_state() -> Arc<ConnectorState> {
    CONNECTOR.with(|state| Arc::clone(state))
}

/// The active bot's connector state.
pub fn connector_status() -> ConnectorStatus {
    CONNECTOR
        .get()
        .map(|state| state.snapshot())
        .unwrap_or_default()
}

/// Telegram outbox rows whose post may have reached Telegram but was never confirmed
/// (`send_uncertain_at`): they are held and never resent, so a message is not posted twice.
/// `hub status` shows the count.
pub async fn uncertain_rows(pool: &SqlitePool) -> Result<i64> {
    Ok(sqlx::query_scalar(
        "SELECT COUNT(*) FROM chat_outbox
          WHERE platform = 'telegram' AND delivered_at IS NULL AND cancelled_at IS NULL
            AND send_uncertain_at IS NOT NULL",
    )
    .fetch_one(pool)
    .await?)
}

/// Whether a held-row count seen now deserves a warning: only when it grew since the last look,
/// so the drain loop does not repeat the same warning every few seconds.
pub fn uncertain_grew(seen: i64, now: i64) -> bool {
    now > seen
}

/// The bot token when one is configured. Tests point it at a stub ([`with_test_api`]).
pub fn bot_token() -> Option<String> {
    #[cfg(any(test, feature = "telegram-stub-api"))]
    if let Some((_, token)) = test_api() {
        return Some(token);
    }
    crate::config::secret_from_env(TOKEN_KEY)
}

/// The owner id in the order the hub config reads it: the daemon environment, then the hub env
/// file as it is on disk now, then the config the daemon opened with. Only a numeric id counts.
pub fn owner_now(
    process: Option<String>,
    file: &std::collections::BTreeMap<String, String>,
    config: Option<&str>,
) -> Option<String> {
    process
        .as_deref()
        .and_then(crate::config::telegram_owner_from)
        .or_else(|| {
            file.get(OWNER_KEY)
                .and_then(|id| crate::config::telegram_owner_from(id))
        })
        .or_else(|| config.and_then(crate::config::telegram_owner_from))
}

/// Whether `token` has a bot token's shape, `<bot id>:<secret>` (as @BotFather issues it), so
/// a pasted chat id, user id or URL is refused before it is stored. The value is not checked
/// with Telegram.
pub fn plausible_token(token: &str) -> bool {
    let Some((id, secret)) = token.trim().split_once(':') else {
        return false;
    };
    (1..=20).contains(&id.len())
        && id.bytes().all(|byte| byte.is_ascii_digit())
        && (20..=100).contains(&secret.len())
        && secret
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
}

// Visible only to the test task that entered `TELEGRAM_API_TEST.scope`; no other test is
// redirected. Outside this crate's tests it exists only with the `telegram-stub-api` feature,
// which only the app's tests enable.
#[cfg(any(test, feature = "telegram-stub-api"))]
tokio::task_local! {
    static TELEGRAM_API_TEST: (String, String);
}

#[cfg(any(test, feature = "telegram-stub-api"))]
fn test_api() -> Option<(String, String)> {
    TELEGRAM_API_TEST.try_with(Clone::clone).ok()
}

/// Runs `future` with the Bot API pointed at a stand-in (base URL, token).
#[cfg(all(any(test, feature = "telegram-stub-api"), feature = "hub-telegram"))]
pub async fn with_test_api<F: std::future::Future>(
    base: String,
    token: String,
    future: F,
) -> F::Output {
    TELEGRAM_API_TEST.scope((base, token), future).await
}

/// The owner conversation of one private chat: scope `telegram:<chat id>`, adapter `telegram`,
/// and the owner's own words, so it may hand over, pause or resume a session like the app.
pub fn owner_channel(chat_id: &str) -> OwnerChannel {
    OwnerChannel {
        channel_key: Cow::Owned(format!("{CHANNEL_PREFIX}{chat_id}")),
        adapter: crate::chat::telegram::PROVIDER,
        owner_authored: true,
    }
}

/// The same chat for a message its owner forwarded: someone else's words, so the turn reads
/// and reports status only ([`super::work_tools`]).
pub fn quoted_channel(chat_id: &str) -> OwnerChannel {
    OwnerChannel {
        owner_authored: false,
        ..owner_channel(chat_id)
    }
}

/// The conversation scope of the private chat `chat_id`: no project, `telegram:<chat id>`.
pub fn scope(chat_id: &str) -> ConversationScope {
    owner_channel(chat_id).scope()
}

/// The Telegram channel `scope` belongs to; `None` for every other scope.
pub fn channel_of_scope(scope: &ConversationScope) -> Option<OwnerChannel> {
    let chat = scope.channel_key.strip_prefix(CHANNEL_PREFIX)?;
    let numeric = !chat.is_empty() && chat.bytes().all(|byte| byte.is_ascii_digit());
    (scope.project_id.is_none() && numeric).then(|| owner_channel(chat))
}

/// `ap:<prompt_id>:<index>`, refused when it would exceed Telegram's 64-byte `callback_data`
/// limit or the prompt id is empty or holds a `:`. The last field tags the screen revision
/// the button was made for ([`revision_tag`]).
pub fn callback_data(prompt_id: &str, screen_revision: &str, index: usize) -> Result<String> {
    if prompt_id.is_empty() || prompt_id.contains(':') {
        return Err(HubError::message(
            "a Telegram approval button needs a prompt id without ':'",
        ));
    }
    let tag = revision_tag(screen_revision);
    let data = format!("{CALLBACK_PREFIX}{prompt_id}:{index}:{tag}");
    if data.len() > CALLBACK_DATA_LIMIT {
        return Err(HubError::message(format!(
            "Telegram callback_data would be {} bytes; the limit is {CALLBACK_DATA_LIMIT}",
            data.len()
        )));
    }
    Ok(data)
}

/// Eight hex digits (FNV-1a) naming a screen revision inside the 64-byte `callback_data`.
pub fn revision_tag(screen_revision: &str) -> String {
    let mut hash: u32 = 0x811c_9dc5;
    for byte in screen_revision.bytes() {
        hash ^= u32::from(byte);
        hash = hash.wrapping_mul(0x0100_0193);
    }
    format!("{hash:08x}")
}

/// The prompt id, option index and revision tag of an `ap:` button.
pub fn parse_callback_data(data: &str) -> Option<(String, u32, String)> {
    let mut fields = data.strip_prefix(CALLBACK_PREFIX)?.split(':');
    let (prompt, index, tag) = (fields.next()?, fields.next()?, fields.next()?);
    if fields.next().is_some()
        || prompt.is_empty()
        || tag.len() != 8
        || !tag.bytes().all(|byte| byte.is_ascii_hexdigit())
    {
        return None;
    }
    Some((prompt.to_owned(), index.parse().ok()?, tag.to_owned()))
}

/// The inline keyboard rows of an approval card, one button per option. `None` when the card
/// cannot be answered from a button (no options, no pane or revision) or a button's
/// `callback_data` would be refused: the notice then goes out as text and the prompt stays
/// answerable from the pane.
pub fn approval_keyboard(card: &crate::sessions::watch::ApprovalCard) -> Option<Vec<Value>> {
    if card.options.is_empty() || card.session_id.is_empty() || card.screen_revision.is_empty() {
        return None;
    }
    let mut rows = Vec::new();
    for (index, label) in card.options.iter().take(25).enumerate() {
        let data = match callback_data(&card.prompt_id, &card.screen_revision, index) {
            Ok(data) => data,
            Err(error) => {
                tracing::warn!(%error, "the approval notice goes to Telegram without buttons");
                return None;
            }
        };
        let label: String = if label.trim().is_empty() {
            format!("Option {}", index + 1)
        } else {
            label.chars().take(64).collect()
        };
        rows.push(json!([{ "text": label, "callback_data": data }]));
    }
    Some(rows)
}

/// Remembers which pane and screen revision the buttons of `card` answer.
pub async fn remember_card(
    conn: &mut sqlx::SqliteConnection,
    card: &crate::sessions::watch::ApprovalCard,
) -> Result<()> {
    let value = json!({
        "sessionId": card.session_id,
        "screenRevision": card.screen_revision,
        "at": crate::storage::now_rfc3339(),
    });
    sqlx::query(
        "INSERT INTO hub_meta(key, value) VALUES(?, ?)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
    )
    .bind(format!("{APPROVAL_PREFIX}{}", card.prompt_id))
    .bind(value.to_string())
    .execute(conn)
    .await?;
    Ok(())
}

/// The (pane, screen revision) remembered for `prompt_id`.
async fn card_for(pool: &SqlitePool, prompt_id: &str) -> Result<Option<(String, String)>> {
    let value: Option<String> = sqlx::query_scalar("SELECT value FROM hub_meta WHERE key = ?")
        .bind(format!("{APPROVAL_PREFIX}{prompt_id}"))
        .fetch_optional(pool)
        .await?;
    Ok(value
        .and_then(|value| serde_json::from_str::<Value>(&value).ok())
        .and_then(|value| {
            let session = value.get("sessionId")?.as_str()?.to_owned();
            let revision = value.get("screenRevision")?.as_str()?.to_owned();
            (!session.is_empty() && !revision.is_empty()).then_some((session, revision))
        }))
}

async fn forget_card(pool: &SqlitePool, prompt_id: &str) -> Result<()> {
    sqlx::query("DELETE FROM hub_meta WHERE key = ?")
        .bind(format!("{APPROVAL_PREFIX}{prompt_id}"))
        .execute(pool)
        .await?;
    Ok(())
}

/// Drops remembered approval prompts older than a week; their panes moved on long ago.
pub async fn prune_cards(pool: &SqlitePool, now: chrono::DateTime<chrono::Utc>) -> Result<u64> {
    let cutoff = (now - chrono::Duration::days(CARD_RETENTION_DAYS)).to_rfc3339();
    let done = sqlx::query(
        "DELETE FROM hub_meta WHERE key LIKE 'telegram_approval:%'
           AND julianday(COALESCE(json_extract(value, '$.at'), '1970-01-01T00:00:00Z')) < julianday(?)",
    )
    .bind(cutoff)
    .execute(pool)
    .await?;
    Ok(done.rows_affected())
}

/// The `getUpdates` offset a restart resumes from.
pub async fn stored_offset(pool: &SqlitePool) -> Result<Option<i64>> {
    let value: Option<String> = sqlx::query_scalar("SELECT value FROM hub_meta WHERE key = ?")
        .bind(OFFSET_KEY)
        .fetch_optional(pool)
        .await?;
    Ok(value.and_then(|value| value.trim().parse().ok()))
}

/// The stored offset when it was stored for `bot` within [`OFFSET_FRESH_HOURS`] of `now`; `None`
/// when there is none, it is too old to send or it may number another bot's updates: Telegram
/// drops every update below the offset it gets ([`unowned_offset`]).
pub async fn fresh_offset(
    pool: &SqlitePool,
    bot: &str,
    now: chrono::DateTime<chrono::Utc>,
) -> Result<Option<i64>> {
    if offset_bot(pool).await?.as_deref() != Some(bot) {
        return Ok(None);
    }
    Ok(recent_offset(pool, now).await?.map(|(offset, _)| offset))
}

/// The offset an older build stored without its bot, within [`OFFSET_FRESH_HOURS`] of `now`, and
/// when it was stored. It is never sent. A message just below it and no newer than that time may
/// be of the last batch that build took, which Telegram returns once more to a poll without an
/// offset; it is skipped when that build handled it ([`Telegram::handled_unnamed`]). A later
/// message is another bot's, whose numbering happens to be close.
pub async fn unowned_offset(
    pool: &SqlitePool,
    now: chrono::DateTime<chrono::Utc>,
) -> Result<Option<(i64, chrono::DateTime<chrono::Utc>)>> {
    if offset_bot(pool).await?.is_some() {
        return Ok(None);
    }
    recent_offset(pool, now).await
}

async fn offset_bot(pool: &SqlitePool) -> Result<Option<String>> {
    Ok(
        sqlx::query_scalar("SELECT value FROM hub_meta WHERE key = ?")
            .bind(OFFSET_BOT_KEY)
            .fetch_optional(pool)
            .await?,
    )
}

async fn recent_offset(
    pool: &SqlitePool,
    now: chrono::DateTime<chrono::Utc>,
) -> Result<Option<(i64, chrono::DateTime<chrono::Utc>)>> {
    let Some(offset) = stored_offset(pool).await? else {
        return Ok(None);
    };
    let at: Option<String> = sqlx::query_scalar("SELECT value FROM hub_meta WHERE key = ?")
        .bind(OFFSET_AT_KEY)
        .fetch_optional(pool)
        .await?;
    Ok(at
        .and_then(|at| chrono::DateTime::parse_from_rfc3339(&at).ok())
        .map(|at| at.with_timezone(&chrono::Utc))
        .filter(|at| now.signed_duration_since(*at) <= chrono::Duration::hours(OFFSET_FRESH_HOURS))
        .map(|at| (offset, at)))
}

/// Records the next offset of `bot` and when. It only moves forward, unless `reset`: a poll that
/// sent no offset takes whatever Telegram numbers its updates from now on.
pub async fn store_offset(pool: &SqlitePool, bot: &str, offset: i64, reset: bool) -> Result<()> {
    use crate::storage::WriteTx;
    let mut tx = pool.begin_write().await?;
    sqlx::query(
        "INSERT INTO hub_meta(key, value) VALUES(?, ?)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value
         WHERE ? OR CAST(hub_meta.value AS INTEGER) < CAST(excluded.value AS INTEGER)",
    )
    .bind(OFFSET_KEY)
    .bind(offset.to_string())
    .bind(reset)
    .execute(&mut *tx)
    .await?;
    for (key, value) in [
        (OFFSET_AT_KEY, crate::storage::now_rfc3339()),
        (OFFSET_BOT_KEY, bot.to_owned()),
    ] {
        sqlx::query(
            "INSERT INTO hub_meta(key, value) VALUES(?, ?)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        )
        .bind(key)
        .bind(value)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(())
}

/// The message a message replies to, as Telegram sends it along.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepliedTo {
    pub message_id: i64,
    pub from_id: Option<i64>,
    /// When it was sent, in Unix seconds.
    pub date: Option<i64>,
    pub text: String,
}

/// One `getUpdates` entry, reduced to what the connector acts on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Update {
    Message {
        update_id: i64,
        /// The user id of the bot this message was fetched for. The configured token may be
        /// another bot's by the time the message is handled.
        bot: String,
        /// When it was sent, in Unix seconds.
        date: Option<i64>,
        chat_id: i64,
        private: bool,
        from_id: Option<i64>,
        from_bot: bool,
        message_id: i64,
        text: String,
        /// The message this one replies to: a notice reply names the notice.
        reply_to: Option<RepliedTo>,
        /// Who wrote it, when the sender forwarded it (or Telegram forwarded it automatically):
        /// the text is then someone else's words, never the sender's instruction.
        forwarded_from: Option<String>,
        files: Vec<Attachment>,
    },
    Callback {
        update_id: i64,
        id: String,
        from_id: i64,
        data: String,
        /// Whether the button sits on a message in a group or channel, where other people read
        /// it; such a click never answers an approval.
        shared: bool,
    },
    Other {
        update_id: i64,
    },
}

impl Update {
    pub fn update_id(&self) -> i64 {
        match self {
            Self::Message { update_id, .. }
            | Self::Callback { update_id, .. }
            | Self::Other { update_id } => *update_id,
        }
    }
}

/// Who a forwarded `message` came from; `None` when it is not forwarded. Reads Bot API 7's
/// `forward_origin`, `is_automatic_forward` and the legacy `forward_from`,
/// `forward_from_chat`, `forward_sender_name` and `forward_date`. Any of them marks the message
/// forwarded, even when no name can be read.
fn forward_origin(message: &Value) -> Option<String> {
    let text = |pointer: &str| {
        message
            .pointer(pointer)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|name| !name.is_empty())
    };
    let forwarded = [
        "forward_origin",
        "forward_from",
        "forward_from_chat",
        "forward_sender_name",
        "forward_date",
    ]
    .iter()
    .any(|key| message.get(key).is_some_and(|value| !value.is_null()))
        || message.get("is_automatic_forward").and_then(Value::as_bool) == Some(true);
    if !forwarded {
        return None;
    }
    let name = text("/forward_origin/sender_user/first_name")
        .or_else(|| text("/forward_origin/sender_user_name"))
        .or_else(|| text("/forward_origin/sender_chat/title"))
        .or_else(|| text("/forward_origin/chat/title"))
        .or_else(|| text("/forward_from/first_name"))
        .or_else(|| text("/forward_sender_name"))
        .or_else(|| text("/forward_from_chat/title"));
    let Some(name) = name else {
        return Some("an unknown sender".to_owned());
    };
    // A display name is someone else's text too: one short quoted line.
    let name: String = name
        .chars()
        .map(|ch| match ch {
            '"' => '\'',
            ch if ch.is_control() => ' ',
            ch => ch,
        })
        .take(64)
        .collect();
    Some(format!("\"{name}\""))
}

/// Parses one update fetched for `bot` (its user id); `None` when it has no `update_id`.
pub fn parse_update(value: &Value, bot: &str) -> Option<Update> {
    let update_id = value.get("update_id")?.as_i64()?;
    if let Some(message) = value.get("message") {
        let (Some(chat_id), Some(message_id)) = (
            message.pointer("/chat/id").and_then(Value::as_i64),
            message.get("message_id").and_then(Value::as_i64),
        ) else {
            return Some(Update::Other { update_id });
        };
        let text = message
            .get("text")
            .or_else(|| message.get("caption"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        return Some(Update::Message {
            update_id,
            bot: bot.to_owned(),
            date: message.get("date").and_then(Value::as_i64),
            chat_id,
            private: message.pointer("/chat/type").and_then(Value::as_str) == Some("private"),
            from_id: message.pointer("/from/id").and_then(Value::as_i64),
            from_bot: message.pointer("/from/is_bot").and_then(Value::as_bool) == Some(true),
            message_id,
            text,
            reply_to: message.get("reply_to_message").and_then(|replied| {
                Some(RepliedTo {
                    message_id: replied.get("message_id")?.as_i64()?,
                    from_id: replied.pointer("/from/id").and_then(Value::as_i64),
                    date: replied.get("date").and_then(Value::as_i64),
                    text: replied
                        .get("text")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned(),
                })
            }),
            forwarded_from: forward_origin(message),
            files: attachments_of(message),
        });
    }
    if let Some(query) = value.get("callback_query") {
        let (Some(id), Some(from_id)) = (
            query.get("id").and_then(Value::as_str),
            query.pointer("/from/id").and_then(Value::as_i64),
        ) else {
            return Some(Update::Other { update_id });
        };
        return Some(Update::Callback {
            update_id,
            id: id.to_owned(),
            from_id,
            data: query
                .get("data")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
            shared: query
                .pointer("/message/chat/type")
                .and_then(Value::as_str)
                .is_some_and(|kind| kind != "private"),
        });
    }
    Some(Update::Other { update_id })
}

/// What one update did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Handled {
    /// Not the owner, not a private chat, or nothing to act on. Nothing was sent.
    Ignored,
    /// An owner reply to a notice, delivered to that notice's pane.
    NoticeReply,
    /// No engine or no owner: the owner got the notice saying so.
    Unavailable,
    /// One of the owner's direct commands, carried out by the hub and answered.
    Command,
    /// Handed to the supervisor's message route, which posts the reply when the turn ends.
    Submitted,
    /// An approval click answered its prompt.
    Answered,
    /// An approval click that could not be answered, or a message the supervisor did not take;
    /// the owner was told why.
    Refused,
}

/// One message of the owner's private chat. `owner_authored` is false for a forwarded message
/// (`text` is then already quoted): its turn reads and reports status only.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct OwnerText {
    pub chat: String,
    pub message_id: i64,
    pub text: String,
    pub owner_authored: bool,
    /// The files that came with it.
    #[serde(default)]
    pub files: Vec<Attachment>,
    /// The message it replies to ([`message_ref`]): a notice's pane takes the reply instead of a
    /// turn.
    #[serde(default)]
    pub reply_to: Option<String>,
    /// The text of an older message it replies to that the bot did not write, as quoted context.
    #[serde(default)]
    pub replied: Option<(String, String)>,
    /// The user id of the bot that got the message. Empty without a configured bot and in a
    /// request stored before the bot was recorded, which keeps the source id it was stored under.
    #[serde(default)]
    pub bot: String,
}

impl OwnerText {
    /// The message's id among its chat's messages of every bot.
    fn turn_id(&self) -> String {
        message_ref(&self.bot, self.message_id)
    }
}

/// How the hub names message `message_id` of a chat with `bot` wherever it stores one: each bot
/// numbers its chats' messages itself, so the number alone may name another bot's message. A
/// number an older build stored alone therefore names no message of a known bot by itself
/// ([`unnamed_notices`]).
fn message_ref(bot: &str, message_id: i64) -> String {
    if bot.is_empty() {
        message_id.to_string()
    } else {
        format!("{bot}:{message_id}")
    }
}

/// The notices in `chat` an older build stored under their message number alone (rows of
/// `watch_notice_bindings`) that are the message `replied`, which `bot` sent: sent by that bot,
/// with the notice's text (its first part when it was split), while the notice was being
/// delivered. Another bot's message of the same number is none of them.
async fn unnamed_notices(
    pool: &SqlitePool,
    bot: &str,
    chat: &str,
    replied: &RepliedTo,
) -> Result<Vec<i64>> {
    let Some(sent) = replied
        .date
        .filter(|_| replied.from_id.is_some_and(|id| id.to_string() == bot))
        .and_then(|date| chrono::DateTime::from_timestamp(date, 0))
    else {
        return Ok(Vec::new());
    };
    let rows: Vec<(i64, String, Option<String>, String, String)> = sqlx::query_as(
        "SELECT b.id, o.text, o.send_chunks_json, o.created_at, o.delivered_at
           FROM watch_notice_bindings b JOIN chat_outbox o ON o.id = b.outbox_id
          WHERE b.platform = ? AND b.channel = ? AND b.message_id = ?
            AND o.delivered_at IS NOT NULL",
    )
    .bind(PLATFORM)
    .bind(chat)
    .bind(replied.message_id.to_string())
    .fetch_all(pool)
    .await?;
    // Telegram trims a message and may change its white space.
    let words = |text: &str| text.split_whitespace().collect::<Vec<_>>().join(" ");
    let at = |time: &str| chrono::DateTime::parse_from_rfc3339(time).ok();
    let is_replied = |text: &str, parts: Option<&str>, created: &str, delivered: &str| {
        let parts: Vec<String> = parts
            .and_then(|parts| serde_json::from_str(parts).ok())
            .unwrap_or_else(|| ADAPTER.split(&crate::outbound_redact::redact(text), false));
        let same_text = parts
            .first()
            .is_some_and(|first| words(first) == words(&replied.text));
        let in_time = at(created).is_some_and(|created| sent >= created - CLOCK_SKEW)
            && at(delivered).is_some_and(|delivered| sent <= delivered + CLOCK_SKEW);
        same_text && in_time
    };
    Ok(rows
        .into_iter()
        .filter(|(_, text, parts, created, delivered)| {
            is_replied(text, parts.as_deref(), created, delivered)
        })
        .map(|(id, ..)| id)
        .collect())
}

/// Stores the notice `replied` is under its bot, when an older build stored its number alone.
async fn name_notice(pool: &SqlitePool, bot: &str, chat: &str, replied: &RepliedTo) -> Result<()> {
    for id in unnamed_notices(pool, bot, chat, replied).await? {
        sqlx::query("UPDATE watch_notice_bindings SET message_id = ? WHERE id = ?")
            .bind(message_ref(bot, replied.message_id))
            .bind(id)
            .execute(pool)
            .await?;
    }
    Ok(())
}

/// The configured bot's own user id; empty without one.
fn current_bot() -> String {
    #[cfg(feature = "hub-telegram")]
    {
        Api::current().map_or_else(String::new, |api| api.bot_id().to_owned())
    }
    #[cfg(not(feature = "hub-telegram"))]
    {
        String::new()
    }
}

/// An owner message whose request is stored and that nothing has carried out yet.
pub struct Queued {
    message: OwnerText,
}

enum Accepted {
    Done(Handled),
    Turn(Queued),
    /// An owner message whose request could not be stored: it is not handled yet.
    Unstored,
}

/// The connector: the hub database, the pane control approvals answer through, the owner's
/// numeric user id.
#[derive(Clone)]
pub struct Telegram {
    pool: SqlitePool,
    control: Arc<dyn AgentControl>,
    owner_id: String,
}

impl Telegram {
    pub fn new(pool: SqlitePool, control: Arc<dyn AgentControl>, owner_id: &str) -> Self {
        Self {
            pool,
            control,
            owner_id: owner_id.trim().to_owned(),
        }
    }

    fn is_owner(&self, from_id: Option<i64>) -> bool {
        !self.owner_id.is_empty() && from_id.is_some_and(|id| id.to_string() == self.owner_id)
    }

    /// Acts on one update. Only the owner's private-chat messages and the owner's button clicks
    /// do anything; everything else is ignored without a reply.
    pub async fn handle_update(&self, update: Update) -> Result<Handled> {
        match self.accept(update).await? {
            Accepted::Done(handled) => Ok(handled),
            Accepted::Turn(queued) => Ok(self.run(queued).await),
            Accepted::Unstored => Err(not_stored()),
        }
    }

    /// Everything an update needs before its offset may be stored: a click is answered, and an
    /// owner message is carried out as a command or stored by the supervisor's message route. A
    /// message the route could not store is given back: Telegram delivers it again.
    async fn accept(&self, update: Update) -> Result<Accepted> {
        let done = |handled| Ok(Accepted::Done(handled));
        match update {
            Update::Message {
                bot,
                chat_id,
                private,
                from_id,
                from_bot,
                message_id,
                text,
                reply_to,
                forwarded_from,
                files,
                ..
            } => {
                let chat = chat_id.to_string();
                let message = incoming(
                    &bot,
                    chat_id,
                    private,
                    from_id,
                    from_bot,
                    message_id,
                    text,
                    reply_to.as_ref().map(|replied| replied.message_id),
                    forwarded_from,
                );
                // No control: typing a notice reply into its pane can take long, so it waits in
                // the queue with the turns ([`Self::run`]) and never holds up the poller.
                let (prompt, owner_authored) =
                    match intake(&self.pool, None, &ADAPTER, &self.owner_id, &message).await {
                        Intake::Ignored => {
                            tracing::debug!(chat_id, private, "telegram message ignored");
                            return done(Handled::Ignored);
                        }
                        Intake::Duplicate => return done(Handled::Ignored),
                        Intake::NoticeReply => return done(Handled::NoticeReply),
                        Intake::Turn {
                            prompt,
                            owner_authored,
                        } => (prompt, owner_authored),
                    };
                // A post of this bot is quoted too: a scheduled (cron) report or a notice the hub
                // posted is not in the session's conversation, and "fix it" must say what.
                let replied = reply_to.as_ref().map(|replied| {
                    let author = match replied.from_id {
                        Some(id) if id.to_string() == bot => {
                            super::intake::OWN_POST_AUTHOR.to_owned()
                        }
                        Some(id) => format!("user {id}"),
                        None => "someone".to_owned(),
                    };
                    (author, replied.text.clone())
                });
                if let Some(notice) = reply_to.filter(|_| owner_authored) {
                    if let Err(error) = name_notice(&self.pool, &bot, &chat, &notice).await {
                        tracing::warn!(%error, "a notice stored without its bot was not read");
                    }
                }
                let message = OwnerText {
                    chat,
                    message_id,
                    text: prompt,
                    owner_authored,
                    files,
                    reply_to: message.reply_to,
                    replied,
                    bot,
                };
                acknowledge_receipt(&message.bot, &message.chat, message.message_id).await;
                // A reply to a notice goes to that notice's pane, which can take long: it waits in
                // the queue ([`Self::run`]) and never holds up the poller.
                if self.replies_to_notice(&message).await {
                    return Ok(Accepted::Turn(Queued { message }));
                }
                Ok(self.submit(&message).await)
            }
            Update::Callback {
                id,
                from_id,
                data,
                shared,
                ..
            } => {
                if !self.is_owner(Some(from_id)) {
                    tracing::debug!(
                        "telegram button click from someone other than the owner ignored"
                    );
                    return done(Handled::Ignored);
                }
                // An approval is answered only in the owner's private chat or the app.
                if shared {
                    acknowledge(&id, &crate::chat::notice::answer_in_app_or_dm()).await;
                    return done(Handled::Refused);
                }
                Ok(Accepted::Done(self.answer_click(&id, &data).await?))
            }
            Update::Other { .. } => done(Handled::Ignored),
        }
    }

    /// The owner's private chat, as an outbox session: the chat id is the owner's user id.
    pub fn session(chat: &str) -> SessionKey {
        SessionKey::new(PLATFORM, None::<String>, chat, None::<String>, chat)
    }

    /// Whether `message` is the owner's reply to one of the hub's notices.
    async fn replies_to_notice(&self, message: &OwnerText) -> bool {
        let Some(notice) = message
            .reply_to
            .as_deref()
            .filter(|_| message.owner_authored)
        else {
            return false;
        };
        match crate::report_feedback::binding_for_thread(
            &self.pool,
            PLATFORM,
            &message.chat,
            notice,
        )
        .await
        {
            Ok(binding) => binding.is_some(),
            Err(error) => {
                tracing::warn!(%error, "the notice a telegram message replies to was not read; it goes to the supervisor");
                false
            }
        }
    }

    /// The owner's message when it is a command the hub carries out itself: its reply.
    async fn command(&self, message: &OwnerText) -> Option<String> {
        if !message.owner_authored {
            return None;
        }
        let principal = owner_turn::owner_principal(&self.pool).await;
        let thread = message
            .reply_to
            .as_deref()
            .map(|replied| (message.chat.as_str(), replied));
        let held = crate::supervisor::owner_commands::hold_questions(&message.text);
        let reply =
            owner_turn::hub_command(&self.pool, thread, principal.as_deref(), &message.text).await;
        drop(held);
        if reply.is_some() {
            // A stopped turn may have given a question back while the command was on its way.
            Box::pin(crate::supervisor::obligations::show_reopened(&self.pool)).await;
        }
        reply
    }

    /// Carries out the owner's message: one of his direct commands at once, any other through the
    /// supervisor's message route into his default session, which posts the reply to this chat.
    /// Once the route stored it (or the owner was answered) it is not taken again; a message the
    /// route could not store is given back, so Telegram delivers it again.
    async fn submit(&self, message: &OwnerText) -> Accepted {
        let id = message.turn_id();
        let answered = |handled| async move {
            super::intake::keep(&self.pool, PLATFORM, &message.chat, &id).await;
            Accepted::Done(handled)
        };
        if let Some(reply) = self.command(message).await {
            super::intake::answer(&self.pool, &Self::session(&message.chat), &reply).await;
            return answered(Handled::Command).await;
        }
        let Some(owner) = owner_turn::owner_principal(&self.pool).await else {
            super::intake::answer(
                &self.pool,
                &Self::session(&message.chat),
                owner_turn::NO_OWNER_NOTICE,
            )
            .await;
            return answered(Handled::Unavailable).await;
        };
        let text = match super::adapter::adapter_for(PLATFORM) {
            Some(messenger) => {
                owner_turn::name_files(
                    messenger,
                    message.text.clone(),
                    &message.files,
                    &message.turn_id(),
                )
                .await
            }
            None => message.text.clone(),
        };
        let submitted = super::intake::to_supervisor(super::intake::ToSupervisor {
            surface: PROVIDER,
            request_id: super::intake::message_request_id(
                PLATFORM,
                &message.chat,
                &message.turn_id(),
            ),
            principal: owner,
            channel: None,
            reply: Self::session(&message.chat),
            text: super::intake::with_context(
                text,
                message.replied.as_ref().and_then(|replied| {
                    super::intake::quoted_context(
                        "the older message this replies to",
                        std::slice::from_ref(replied),
                    )
                }),
            ),
            reply_to: message.reply_to.clone(),
            cwd: None,
            forwarded: !message.owner_authored,
            title: None,
        })
        .await;
        match submitted {
            Ok(_) => answered(Handled::Submitted).await,
            Err(error) if error.code == crate::supervisor::messages::MESSAGE_STORE => {
                tracing::warn!(code = %error.code, message = %error.message, "a telegram message was not stored; it is taken when it is delivered again");
                super::intake::release(&self.pool, PLATFORM, &message.chat, &message.turn_id());
                Accepted::Unstored
            }
            Err(error) => {
                tracing::warn!(code = %error.code, message = %error.message, "a telegram message was not taken by the supervisor");
                super::intake::answer(
                    &self.pool,
                    &Self::session(&message.chat),
                    &super::intake::refusal_text(&error),
                )
                .await;
                answered(Handled::Refused).await
            }
        }
    }

    /// Carries out a queued owner reply to a notice: that notice's pane takes it; when the notice
    /// no longer has one, it goes to the supervisor like any message.
    pub async fn run(&self, queued: Queued) -> Handled {
        let Queued { message } = queued;
        if self.answered_notice(&message).await {
            super::intake::keep(&self.pool, PLATFORM, &message.chat, &message.turn_id()).await;
            return Handled::NoticeReply;
        }
        match self.submit(&message).await {
            Accepted::Done(handled) => handled,
            // The update's offset is already stored: Telegram will not deliver it again.
            Accepted::Turn(_) | Accepted::Unstored => {
                super::intake::answer(
                    &self.pool,
                    &Self::session(&message.chat),
                    &crate::locale::text(
                        "이 메시지를 저장하지 못했습니다. 다시 보내 주세요.",
                        "This message could not be stored. Please send it again.",
                    ),
                )
                .await;
                Handled::Refused
            }
        }
    }

    /// Whether the message was the owner's reply to a notice and went to that notice's pane.
    async fn answered_notice(&self, message: &OwnerText) -> bool {
        // Someone else's words never reach a pane, even as a reply to a notice.
        let Some(notice) = message
            .reply_to
            .as_deref()
            .filter(|_| message.owner_authored)
        else {
            return false;
        };
        super::notice_reply::deliver_watch_reply(
            self.control.as_ref(),
            &self.pool,
            PLATFORM,
            &message.chat,
            notice,
            &message.text,
            // Only the owner's private chat reaches here ([`ChannelAdapter::is_owner`]).
            true,
        )
        .await
    }

    async fn answer_click(&self, callback_id: &str, data: &str) -> Result<Handled> {
        let Some((prompt_id, index, tag)) = parse_callback_data(data) else {
            acknowledge(callback_id, "This button is not one Ferryx sent.").await;
            return Ok(Handled::Refused);
        };
        let Some((session_id, screen_revision)) = card_for(&self.pool, &prompt_id).await? else {
            acknowledge(callback_id, "This question is no longer open.").await;
            return Ok(Handled::Refused);
        };
        // A button made for an earlier screen of the same prompt never answers the newer one.
        if revision_tag(&screen_revision) != tag {
            acknowledge(
                callback_id,
                "This question changed since these buttons were sent; use the newest ones.",
            )
            .await;
            return Ok(Handled::Refused);
        }
        let click = ApprovalClick {
            session_id,
            prompt_id: prompt_id.clone(),
            screen_revision,
            option_index: index,
            decision: "once".to_owned(),
        };
        let op = answer_op(&click, &format!("telegram-approval-{prompt_id}"));
        match self.control.execute(None, op).await {
            Ok(_) => {
                acknowledge(callback_id, "Answered.").await;
                if let Err(error) = forget_card(&self.pool, &prompt_id).await {
                    tracing::warn!(%error, "an answered Telegram approval card was not forgotten");
                }
                Ok(Handled::Answered)
            }
            Err(error) => {
                tracing::warn!(%error, "a Telegram approval click was not answered");
                let detail: String = error.to_string().chars().take(160).collect();
                acknowledge(callback_id, &format!("Not answered: {detail}")).await;
                Ok(Handled::Refused)
            }
        }
    }
}

fn not_stored() -> HubError {
    HubError::message("an owner message was not stored; it is taken when it is delivered again")
}

/// A parsed message update in the neutral inbound form.
#[allow(clippy::too_many_arguments)]
fn incoming(
    bot: &str,
    chat_id: i64,
    private: bool,
    from_id: Option<i64>,
    from_bot: bool,
    message_id: i64,
    text: String,
    reply_to: Option<i64>,
    forwarded_from: Option<String>,
) -> Incoming {
    Incoming {
        chat: chat_id.to_string(),
        message_id: message_ref(bot, message_id),
        sender: from_id.map(|id| id.to_string()).unwrap_or_default(),
        sender_is_bot: from_bot,
        private,
        text,
        reply_to: reply_to.map(|id| message_ref(bot, id)),
        forwarded_from,
    }
}

/// The files of a `message`: a document, audio, video, voice note or the largest photo size.
fn attachments_of(message: &Value) -> Vec<Attachment> {
    let largest_photo = message
        .get("photo")
        .and_then(Value::as_array)
        .and_then(|sizes| sizes.last());
    ["document", "audio", "video", "voice"]
        .iter()
        .filter_map(|kind| message.get(*kind).map(|file| (*kind, file)))
        .chain(largest_photo.map(|file| ("photo", file)))
        .filter_map(|(kind, file)| {
            Some(Attachment {
                id: file.get("file_id")?.as_str()?.to_owned(),
                name: file
                    .get("file_name")
                    .and_then(Value::as_str)
                    .unwrap_or(kind)
                    .to_owned(),
                url: None,
            })
        })
        .collect()
}

/// Runs the owner's message again: its earlier turn failed or was cut off.
pub async fn resume(pool: &SqlitePool, control: Arc<dyn AgentControl>, message: &OwnerText) {
    let telegram = Telegram::new(pool.clone(), control, &message.chat);
    // The same message id is the same message: a request the route already has is not run again.
    if let Accepted::Unstored = telegram.submit(message).await {
        tracing::warn!("a resumed telegram message was not stored; it is resumed again later");
    }
}

/// Posts every due Telegram outbox row: rows queued without a post of their own (system-turn
/// reports, digests) and rows whose first post failed.
pub async fn drain_outbox(pool: &SqlitePool) -> Result<u64> {
    super::reply::drain(
        pool,
        Some(PLATFORM),
        DRAIN_SETTLE,
        super::reply::OUTBOX_MAX_AGE,
    )
    .await
}

/// [`drain_outbox`] every few seconds, and the approval-prompt prune once an hour.
pub async fn drain_forever(pool: SqlitePool) {
    let mut ticks = tokio::time::interval(DRAIN_EVERY);
    ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut pruned_at = std::time::Instant::now();
    let mut uncertain_seen = 0;
    loop {
        ticks.tick().await;
        match drain_outbox(&pool).await {
            Ok(0) => {}
            Ok(count) => tracing::info!(count, "telegram outbox rows posted"),
            Err(error) => tracing::warn!(%error, "telegram outbox drain failed"),
        }
        match uncertain_rows(&pool).await {
            Ok(held) => {
                if uncertain_grew(uncertain_seen, held) {
                    tracing::warn!(
                        held,
                        "telegram outbox rows are held: their post may have reached Telegram but \
                         was not confirmed, so they are never resent; `ferryx hub status` counts them"
                    );
                }
                uncertain_seen = held;
            }
            Err(error) => tracing::debug!(%error, "held telegram outbox rows were not counted"),
        }
        if pruned_at.elapsed() >= std::time::Duration::from_secs(3600) {
            pruned_at = std::time::Instant::now();
            if let Err(error) = prune_cards(&pool, chrono::Utc::now()).await {
                tracing::warn!(%error, "old telegram approval prompts were not pruned");
            }
        }
    }
}

/// 2s, doubling, capped at 60s. Attempt 0 waits 2s.
pub fn reconnect_backoff(attempt: u32) -> std::time::Duration {
    std::time::Duration::from_secs((2u64 << attempt.min(5)).min(60))
}

/// A refused or failed Bot API call. Neither variant carries the request URL, which holds the
/// token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApiError {
    /// Telegram answered `ok: false` (or a non-2xx status).
    Refused {
        code: u16,
        description: String,
        retry_after: Option<u64>,
    },
    /// The request never reached Telegram (no connection), so nothing was done.
    Unsent(String),
    /// The request may have reached Telegram, but no readable answer came back.
    Transport(String),
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Refused {
                code, description, ..
            } => write!(f, "telegram refused the call: {code} {description}"),
            Self::Unsent(error) => write!(f, "telegram was not reached: {error}"),
            Self::Transport(error) => write!(f, "telegram call failed: {error}"),
        }
    }
}

impl From<ApiError> for HubError {
    fn from(error: ApiError) -> Self {
        match error {
            ApiError::Refused {
                code, description, ..
            } => HubError::TelegramRefused { code, description },
            error @ ApiError::Unsent(_) => HubError::Unsent(error.to_string()),
            error => HubError::message(error.to_string()),
        }
    }
}

/// Why one poll did not complete.
#[derive(Debug)]
pub enum PollError {
    Api(ApiError),
    Hub(HubError),
}

impl std::fmt::Display for PollError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Api(error) => error.fmt(f),
            Self::Hub(error) => error.fmt(f),
        }
    }
}

impl From<HubError> for PollError {
    fn from(error: HubError) -> Self {
        Self::Hub(error)
    }
}

/// Answers a button click so the owner's client stops waiting. Best effort.
async fn acknowledge(callback_id: &str, text: &str) {
    #[cfg(feature = "hub-telegram")]
    {
        let Some(api) = Api::current() else {
            return;
        };
        let body = json!({ "callback_query_id": callback_id, "text": text });
        if let Err(error) = api.call("answerCallbackQuery", &body, SEND_TIMEOUT).await {
            tracing::warn!(%error, "telegram button click was not acknowledged");
        }
    }
    #[cfg(not(feature = "hub-telegram"))]
    {
        let _ = (callback_id, text);
    }
}

/// The read receipt of an owner message: an "eyes" reaction, or, where the chat or the Bot API
/// does not take reactions, the typing action. Only `bot`, which got the message, sends it:
/// another bot's message of the same number is another one. Best effort; nothing waits for it.
async fn acknowledge_receipt(bot: &str, chat: &str, message_id: i64) {
    #[cfg(feature = "hub-telegram")]
    {
        if !crate::holder::is_holder_now() {
            return;
        }
        let Some(api) = Api::current().filter(|api| api.bot_id() == bot) else {
            return;
        };
        let reaction = json!({
            "chat_id": chat,
            "message_id": message_id,
            "reaction": [{ "type": "emoji", "emoji": READ_RECEIPT_EMOJI }],
        });
        if let Err(error) = api
            .call("setMessageReaction", &reaction, SEND_TIMEOUT)
            .await
        {
            tracing::debug!(%error, "telegram read receipt reaction failed; sending the typing action");
            let typing = json!({ "chat_id": chat, "action": "typing" });
            if let Err(error) = api.call("sendChatAction", &typing, SEND_TIMEOUT).await {
                tracing::debug!(%error, "telegram typing action failed");
            }
        }
    }
    #[cfg(not(feature = "hub-telegram"))]
    {
        let _ = (bot, chat, message_id);
    }
}

/// The read receipt reaction: Telegram's "eyes".
pub const READ_RECEIPT_EMOJI: &str = "\u{1F440}";

#[cfg(feature = "hub-telegram")]
const SEND_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);

/// A Bot API endpoint: base URL and token.
#[cfg(feature = "hub-telegram")]
pub struct Api {
    base: String,
    token: String,
}

#[cfg(feature = "hub-telegram")]
impl Api {
    /// The configured bot (or a test's stand-in); `None` without a token.
    pub fn current() -> Option<Self> {
        #[cfg(any(test, feature = "telegram-stub-api"))]
        if let Some((base, token)) = test_api() {
            return Some(Self { base, token });
        }
        // A test of this crate talks to its own stand-in or to nothing: never to Telegram with
        // a token the machine happens to have.
        #[cfg(any(test, feature = "test-support"))]
        {
            None
        }
        #[cfg(not(any(test, feature = "test-support")))]
        {
            Some(Self {
                base: "https://api.telegram.org".to_owned(),
                token: bot_token()?,
            })
        }
    }

    /// The bot's own user id, the part of its token before the colon.
    fn bot_id(&self) -> &str {
        self.token.split(':').next().unwrap_or_default()
    }

    /// The [`message_ref`] of a message this bot just sent (`sent` is its `sendMessage` result).
    fn sent_ref(&self, sent: &Value) -> Option<String> {
        let id = sent.get("message_id").and_then(Value::as_i64)?;
        Some(message_ref(self.bot_id(), id))
    }

    /// The number of the message `message` names ([`message_ref`]) when this bot has it.
    fn own_message<'a>(&self, message: &'a str) -> Option<&'a str> {
        let (bot, number) = message.split_once(':')?;
        (bot == self.bot_id()).then_some(number)
    }

    fn client() -> &'static reqwest::Client {
        static CLIENT: std::sync::OnceLock<reqwest::Client> = std::sync::OnceLock::new();
        CLIENT.get_or_init(reqwest::Client::new)
    }

    /// One Bot API call; the `result` of an `ok` answer.
    pub async fn call(
        &self,
        method: &str,
        body: &Value,
        timeout: std::time::Duration,
    ) -> std::result::Result<Value, ApiError> {
        let redacted;
        let body = match body.get("text").and_then(Value::as_str) {
            Some(text) if matches!(method, "sendMessage" | "editMessageText") => {
                let mut copy = body.clone();
                copy["text"] = Value::String(crate::outbound_redact::redact(text));
                redacted = copy;
                &redacted
            }
            _ => body,
        };
        let url = format!("{}/bot{}/{method}", self.base, self.token);
        super::slack::refuse_live_endpoint(&self.base)
            .map_err(|error| ApiError::Unsent(error.to_string()))?;
        let response = Self::client()
            .post(url)
            .json(body)
            .timeout(timeout)
            .send()
            .await
            .map_err(Self::unsent_or_transport)?;
        let result = Self::answer(response).await?;
        if method == "sendMessage" {
            let field = |key: &str| body.get(key).and_then(Value::as_str).unwrap_or_default();
            self.note_post(field("chat_id"), field("text"), &result)
                .await;
        }
        Ok(result)
    }

    /// Records a message this bot put in `chat` ([`super::posts`]); `sent` is the API's answer.
    async fn note_post(&self, chat: &str, text: &str, sent: &Value) {
        super::posts::record(super::posts::Post {
            platform: PLATFORM,
            channel: chat,
            thread: None,
            message: self.sent_ref(sent).as_deref(),
            text,
        })
        .await;
    }

    fn unsent_or_transport(error: reqwest::Error) -> ApiError {
        let definite = error.is_connect() || error.is_builder();
        let error = error.without_url().to_string();
        if definite {
            ApiError::Unsent(error)
        } else {
            ApiError::Transport(error)
        }
    }

    /// Posts `bytes` as a document into `chat`.
    async fn send_document(
        &self,
        chat: &str,
        name: &str,
        bytes: Vec<u8>,
    ) -> std::result::Result<Value, ApiError> {
        super::slack::refuse_live_endpoint(&self.base)
            .map_err(|error| ApiError::Unsent(error.to_string()))?;
        let form = reqwest::multipart::Form::new()
            .text("chat_id", chat.to_owned())
            .part(
                "document",
                reqwest::multipart::Part::bytes(bytes).file_name(name.to_owned()),
            );
        let response = Self::client()
            .post(format!("{}/bot{}/sendDocument", self.base, self.token))
            .multipart(form)
            .timeout(SEND_TIMEOUT)
            .send()
            .await
            .map_err(Self::unsent_or_transport)?;
        let sent = Self::answer(response).await?;
        self.note_post(chat, "", &sent).await;
        Ok(sent)
    }

    /// The bytes of the file `file_id`.
    async fn file(&self, file_id: &str) -> std::result::Result<Vec<u8>, ApiError> {
        let file = self
            .call("getFile", &json!({ "file_id": file_id }), SEND_TIMEOUT)
            .await?;
        let path = file
            .get("file_path")
            .and_then(Value::as_str)
            .ok_or_else(|| ApiError::Transport("getFile returned no file_path".to_owned()))?;
        let response = Self::client()
            .get(format!("{}/file/bot{}/{path}", self.base, self.token))
            .timeout(SEND_TIMEOUT)
            .send()
            .await
            .map_err(Self::unsent_or_transport)?;
        if !response.status().is_success() {
            return Err(ApiError::Transport(format!(
                "file download failed: {}",
                response.status()
            )));
        }
        response
            .bytes()
            .await
            .map(|bytes| bytes.to_vec())
            .map_err(|error| ApiError::Transport(error.without_url().to_string()))
    }

    /// The `result` of an `ok` answer.
    async fn answer(response: reqwest::Response) -> std::result::Result<Value, ApiError> {
        let status = response.status();
        let text = response
            .text()
            .await
            .map_err(|error| ApiError::Transport(error.without_url().to_string()))?;
        let answer: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
        if status.is_success() && answer.get("ok").and_then(Value::as_bool) == Some(true) {
            return Ok(answer.get("result").cloned().unwrap_or(Value::Null));
        }
        let code = answer
            .get("error_code")
            .and_then(Value::as_u64)
            .and_then(|code| u16::try_from(code).ok())
            .unwrap_or(status.as_u16());
        Err(ApiError::Refused {
            code,
            description: answer
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or("no description")
                .chars()
                .take(300)
                .collect(),
            retry_after: answer
                .pointer("/parameters/retry_after")
                .and_then(Value::as_u64),
        })
    }

    /// Sends `text` to `chat`, split at [`MESSAGE_LIMIT`]: the first part as a reply to
    /// `reply_to` when given, the keyboard on the last part. Returns the first part's message.
    async fn send_text(
        &self,
        chat: &str,
        text: &str,
        reply_to: Option<&str>,
        keyboard: Option<&[Value]>,
    ) -> Result<Option<PostedMessage>> {
        let parts = ADAPTER.split(text, false);
        let last = parts.len().saturating_sub(1);
        let mut first = None;
        for (index, part) in parts.iter().enumerate() {
            let mut body = json!({
                "chat_id": chat,
                "text": part,
                "link_preview_options": { "is_disabled": true },
            });
            if let Some(id) = reply_to
                .filter(|_| index == 0)
                .and_then(|id| id.parse::<i64>().ok())
            {
                body["reply_parameters"] =
                    json!({ "message_id": id, "allow_sending_without_reply": true });
            }
            if let Some(rows) = keyboard.filter(|_| index == last) {
                body["reply_markup"] = json!({ "inline_keyboard": rows });
            }
            let sent = match self.call("sendMessage", &body, SEND_TIMEOUT).await {
                Ok(sent) => sent,
                // Earlier parts are in the chat already, so this is no refusal of the whole text.
                Err(error) if index > 0 => {
                    return Err(HubError::message(format!(
                        "telegram took {index} of {} parts: {error}",
                        parts.len()
                    )));
                }
                Err(error) => return Err(error.into()),
            };
            if index == 0 {
                first = self.sent_ref(&sent);
            }
        }
        if parts.is_empty() {
            return Ok(None);
        }
        Ok(Some(PostedMessage {
            channel: chat.to_owned(),
            ts: first,
        }))
    }
}

/// Telegram as a [`ChannelAdapter`].
pub struct TelegramAdapter;

#[async_trait]
impl ChannelAdapter for TelegramAdapter {
    fn provider(&self) -> ChannelProvider {
        PROVIDER
    }

    async fn resume(&self, pool: &SqlitePool, control: Arc<dyn AgentControl>, data: Value) {
        match serde_json::from_value::<OwnerText>(data) {
            Ok(message) => resume(pool, control, &message).await,
            Err(error) => tracing::error!(%error, "a stored Telegram turn is unreadable"),
        }
    }

    /// A binding is the owner's private chat, whose id is the owner's user id; it has no
    /// threads.
    fn bound_session(&self, channel: &str, _: Option<String>, _: &str) -> SessionKey {
        SessionKey::new(PLATFORM, None::<String>, channel, None::<String>, channel)
    }

    fn owner_words_teach(&self) -> bool {
        false
    }

    /// A group's chat id is negative; a private chat's is the user's own id.
    fn is_private(&self, chat: &str) -> bool {
        !chat.is_empty() && !chat.starts_with('-')
    }

    fn is_shared(&self, chat: &str) -> bool {
        chat.starts_with('-')
    }

    fn available(&self) -> bool {
        cfg!(feature = "hub-telegram")
    }

    fn abilities(&self) -> Abilities {
        Abilities {
            buttons: true,
            max_text: MESSAGE_LIMIT,
            unit: LengthUnit::Utf16,
        }
    }

    /// The owner talks to the bot in his private chat only.
    fn is_owner(&self, message: &Incoming, owner_id: &str) -> bool {
        message.private
            && !message.sender_is_bot
            && !owner_id.is_empty()
            && message.sender == owner_id
    }

    async fn send(&self, session: &SessionKey, text: &str) -> Result<Option<PostedMessage>> {
        #[cfg(feature = "hub-telegram")]
        {
            if !crate::holder::is_holder_now() {
                return Ok(None);
            }
            let Some(api) = Api::current() else {
                return Ok(None);
            };
            return api.send_text(&session.channel_id, text, None, None).await;
        }
        #[cfg(not(feature = "hub-telegram"))]
        {
            let _ = (session, text);
            Ok(None)
        }
    }

    /// A refusal or a request that never reached Telegram is `Rejected` (a retry may send it);
    /// a request that may have reached it is `Uncertain`.
    async fn send_part(
        &self,
        session: &SessionKey,
        part: &str,
        buttons: Option<Value>,
    ) -> SlackSend {
        #[cfg(feature = "hub-telegram")]
        {
            let Some(api) = Api::current() else {
                return SlackSend::NotSent;
            };
            let mut body = json!({
                "chat_id": session.channel_id,
                "text": part,
                "link_preview_options": { "is_disabled": true },
            });
            if let Some(rows) = buttons {
                body["reply_markup"] = json!({ "inline_keyboard": rows });
            }
            return match api.call("sendMessage", &body, SEND_TIMEOUT).await {
                Ok(sent) => SlackSend::Posted(PostedMessage {
                    channel: session.channel_id.clone(),
                    ts: api.sent_ref(&sent),
                }),
                Err(error @ (ApiError::Refused { .. } | ApiError::Unsent(_))) => {
                    SlackSend::Rejected(error.into())
                }
                Err(error @ ApiError::Transport(_)) => SlackSend::Uncertain(error.into()),
            };
        }
        #[cfg(not(feature = "hub-telegram"))]
        {
            let _ = (session, part, buttons);
            SlackSend::NotSent
        }
    }

    /// A plain message when the configured bot is not the one that has `message_id`.
    async fn reply(&self, channel: &str, message_id: &str, text: &str) -> Result<()> {
        #[cfg(feature = "hub-telegram")]
        {
            if !crate::holder::is_holder_now() {
                return Ok(());
            }
            let Some(api) = Api::current() else {
                return Ok(());
            };
            let own = api.own_message(message_id);
            api.send_text(channel, text, own, None).await?;
        }
        #[cfg(not(feature = "hub-telegram"))]
        {
            let _ = (channel, message_id, text);
        }
        Ok(())
    }

    async fn health(&self, probe: &HealthProbe<'_>) -> ChannelHealth {
        // Counted whatever the build: held rows stay in the database across a rebuild.
        let held = uncertain_rows(probe.pool).await.unwrap_or(0);
        #[cfg(feature = "hub-telegram")]
        let (token, owner, status) = {
            let config_owner = self.configured_owner(probe.config).map(str::to_owned);
            // Read fresh, so `ferryx hub telegram set-token` and `set-owner` show at once.
            let (token, owner) = crate::running_bot::spawn_blocking(move || {
                // A withheld token is still configured: the connector waits for the gate.
                let token =
                    bot_token().is_some() || crate::config::configured_secret(TOKEN_KEY).is_some();
                let owner = owner_now(
                    // The daemon environment names the owner of `default` alone.
                    crate::hub_env::process_setting(OWNER_KEY),
                    &crate::hub_env::read_file_env(),
                    config_owner.as_deref(),
                );
                (token, owner.is_some())
            })
            .await
            .unwrap_or_default();
            (token, owner, connector_status())
        };
        #[cfg(not(feature = "hub-telegram"))]
        let (token, owner, status) = (false, false, ConnectorStatus::default());
        telegram_health(probe.running, token, owner, status, held)
    }

    fn leads_with_owner_chat(&self) -> bool {
        true
    }

    fn scope_owner(&self, scope: &ConversationScope) -> Option<ScopeOwner> {
        channel_of_scope(scope).map(|_| ScopeOwner::Chat)
    }

    fn configured_owner<'a>(&self, config: &'a HubConfig) -> Option<&'a str> {
        config.setting(CONFIG_OWNER_KEY)
    }

    fn label(&self) -> (&'static str, &'static str) {
        ("텔레그램", "Telegram")
    }

    fn secrets(&self) -> &'static [Secret] {
        &[Secret {
            names: &[TOKEN_KEY],
            file: "telegram-bot-token",
            prefix: "",
        }]
    }

    fn apply_env(&self, config: &mut HubConfig, lookup: &dyn Fn(&str) -> Option<String>) {
        if let Some(id) = lookup(OWNER_KEY) {
            config.set_setting(CONFIG_OWNER_KEY, Some(id));
        }
        let owner = config
            .setting(CONFIG_OWNER_KEY)
            .and_then(telegram_owner_from);
        config.set_setting(CONFIG_OWNER_KEY, owner);
    }

    fn owner_variable(&self) -> &'static str {
        OWNER_KEY
    }

    fn owner_hint(&self) -> String {
        format!("set {OWNER_KEY} (or ownerTelegramId in the hub config file) to the owner's numeric Telegram user id")
    }

    fn capabilities(&self) -> Capabilities {
        let built = self.available();
        Capabilities {
            edit: built,
            upload: built,
            download: built,
            typing: built,
        }
    }

    /// Long polling and the outbox drain, only with a bot token and the owner's numeric id.
    async fn connect(&self, context: &ListenContext) -> Option<Listener> {
        #[cfg(feature = "hub-telegram")]
        {
            let configured = context.config.setting(CONFIG_OWNER_KEY).map(str::to_owned);
            // A test's stand-in is task-local: the blocking thread below does not see it.
            #[cfg(any(test, feature = "telegram-stub-api"))]
            let stubbed = test_api().is_some();
            #[cfg(not(any(test, feature = "telegram-stub-api")))]
            let stubbed = false;
            let (token, owner) = crate::running_bot::spawn_blocking(move || {
                // A withheld token is still configured: the connector waits for the gate.
                let token = stubbed
                    || bot_token().is_some()
                    || crate::config::configured_secret(TOKEN_KEY).is_some();
                let owner = owner_now(
                    // The daemon environment names the owner of `default` alone.
                    crate::hub_env::process_setting(OWNER_KEY),
                    &crate::hub_env::read_file_env(),
                    configured.as_deref(),
                );
                (token, owner)
            })
            .await
            .unwrap_or_default();
            if !token {
                return None;
            }
            let Some(owner) = owner else {
                tracing::warn!(
                    "a Telegram bot token is set but FERRYX_HUB_TELEGRAM_OWNER is not; the Telegram connector stays off"
                );
                return None;
            };
            let telegram =
                Telegram::new(context.pool.clone(), Arc::clone(&context.control), &owner);
            Some(Listener {
                tokens: Box::new(|| vec![bot_token()]),
                run: Box::new(move || Box::pin(telegram.clone().serve())),
                beside: Vec::new(),
                installed: None,
            })
        }
        #[cfg(not(feature = "hub-telegram"))]
        {
            let _ = context;
            None
        }
    }

    /// One `getUpdates` entry.
    fn receive(&self, event: &Value) -> Vec<Received> {
        let Some(Update::Message {
            bot,
            chat_id,
            private,
            from_id,
            from_bot,
            message_id,
            text,
            reply_to,
            forwarded_from,
            files,
            ..
        }) = parse_update(event, &current_bot())
        else {
            return Vec::new();
        };
        vec![Received {
            message: incoming(
                &bot,
                chat_id,
                private,
                from_id,
                from_bot,
                message_id,
                text,
                reply_to.map(|replied| replied.message_id),
                forwarded_from,
            ),
            thread: None,
            attachments: files,
        }]
    }

    async fn deliver(&self, chat: &str, _thread: Option<&str>, text: &str) -> Result<bool> {
        deliver(chat, text).await
    }

    async fn edit(&self, chat: &str, message_id: &str, text: &str) -> Delivery<bool> {
        #[cfg(feature = "hub-telegram")]
        {
            let Some(api) = Api::current().filter(|_| crate::holder::is_holder_now()) else {
                return Ok(false);
            };
            let id = api
                .own_message(message_id)
                .and_then(|number| number.parse::<i64>().ok())
                .ok_or_else(|| {
                    let error = "the telegram message is not one of the configured bot's";
                    DeliveryError::Permanent(HubError::message(error))
                })?;
            let body = json!({ "chat_id": chat, "message_id": id, "text": text });
            api.call("editMessageText", &body, SEND_TIMEOUT)
                .await
                .map_err(HubError::from)?;
            Ok(true)
        }
        #[cfg(not(feature = "hub-telegram"))]
        {
            let _ = (chat, message_id, text);
            Err(DeliveryError::Unsupported("edit a message"))
        }
    }

    async fn upload(
        &self,
        chat: &str,
        _thread: Option<&str>,
        name: &str,
        bytes: Vec<u8>,
    ) -> Delivery<bool> {
        #[cfg(feature = "hub-telegram")]
        {
            let Some(api) = Api::current().filter(|_| crate::holder::is_holder_now()) else {
                return Ok(false);
            };
            api.send_document(chat, name, bytes)
                .await
                .map_err(HubError::from)?;
            Ok(true)
        }
        #[cfg(not(feature = "hub-telegram"))]
        {
            let _ = (chat, name, bytes);
            Err(DeliveryError::Unsupported("send a file"))
        }
    }

    async fn download(&self, attachment: &Attachment) -> Delivery<Vec<u8>> {
        #[cfg(feature = "hub-telegram")]
        {
            let api = Api::current()
                .ok_or_else(|| HubError::config("the Telegram bot token is not set"))?;
            Ok(api.file(&attachment.id).await.map_err(HubError::from)?)
        }
        #[cfg(not(feature = "hub-telegram"))]
        {
            let _ = attachment;
            Err(DeliveryError::Unsupported("read a file"))
        }
    }

    async fn typing(&self, chat: &str) -> Delivery<bool> {
        #[cfg(feature = "hub-telegram")]
        {
            let Some(api) = Api::current().filter(|_| crate::holder::is_holder_now()) else {
                return Ok(false);
            };
            let body = json!({ "chat_id": chat, "action": "typing" });
            api.call("sendChatAction", &body, SEND_TIMEOUT)
                .await
                .map_err(HubError::from)?;
            Ok(true)
        }
        #[cfg(not(feature = "hub-telegram"))]
        {
            let _ = chat;
            Err(DeliveryError::Unsupported("show typing"))
        }
    }

    fn buttons(&self, _text: &str, card: &ApprovalCard) -> Option<Value> {
        approval_keyboard(card).map(Value::Array)
    }

    async fn remember_buttons(
        &self,
        conn: &mut sqlx::SqliteConnection,
        card: &ApprovalCard,
    ) -> Result<()> {
        remember_card(conn, card).await
    }
}

/// Posts one cron or lane delivery into a Telegram chat.
///
/// Returns `Ok(false)` when this process is not the lease holder, no bot token is configured,
/// the text is empty after redaction, or the crate was built without `hub-telegram`.
pub async fn deliver(chat_id: &str, text: &str) -> crate::Result<bool> {
    if !crate::holder::is_holder_now() {
        return Ok(false);
    }
    let redacted = crate::outbound_redact::redact(text);
    if redacted.trim().is_empty() {
        return Ok(false);
    }
    #[cfg(feature = "hub-telegram")]
    {
        let session = SessionKey::new(PLATFORM, None::<String>, chat_id, None::<String>, "cron");
        Ok(ADAPTER.send(&session, &redacted).await?.is_some())
    }
    #[cfg(not(feature = "hub-telegram"))]
    {
        let _ = chat_id;
        Ok(false)
    }
}

#[cfg(feature = "hub-telegram")]
impl Telegram {
    /// One `getUpdates` round. Button clicks are answered at once. Adds the owner's messages, in
    /// `update_id` order, to `turns` for the caller to carry out one at a time, also when the round
    /// fails, so neither a long turn nor a command that waits stops the next update from being
    /// read. The next offset is stored only after every message of the batch is stored as a request
    /// or finished: a crash or a message that could not be stored has Telegram deliver the batch
    /// again, and a stored request is never taken twice.
    async fn poll_batch(
        &self,
        api: &Api,
        turns: &mut Vec<Queued>,
    ) -> std::result::Result<(), PollError> {
        let mut body = json!({
            "timeout": POLL_TIMEOUT_SECONDS,
            "allowed_updates": ALLOWED_UPDATES,
        });
        // An offset older than six days is not sent: Telegram may have restarted its numbering.
        // Nor is one that numbers, or may number, another bot's updates.
        let now = chrono::Utc::now();
        let fresh = fresh_offset(&self.pool, api.bot_id(), now).await?;
        let unowned = unowned_offset(&self.pool, now).await?;
        if let Some(offset) = fresh {
            body["offset"] = json!(offset);
        }
        let wait = std::time::Duration::from_secs(POLL_TIMEOUT_SECONDS + 15);
        let result = api
            .call("getUpdates", &body, wait)
            .await
            .map_err(PollError::Api)?;
        let mut updates: Vec<Update> = result
            .as_array()
            .map(|updates| {
                updates
                    .iter()
                    .filter_map(|update| parse_update(update, api.bot_id()))
                    .collect()
            })
            .unwrap_or_default();
        updates.sort_by_key(Update::update_id);
        let next = updates.iter().map(Update::update_id).max();
        // The bot of that offset returns its last batch whole, the update right below it included.
        let unowned = unowned.filter(|(offset, _)| {
            updates
                .iter()
                .any(|update| update.update_id() == offset - 1)
        });
        if let Some((offset, stored_at)) = unowned {
            let batch = offset - UPDATES_BATCH..offset;
            let mut taken = Vec::with_capacity(updates.len());
            for update in updates {
                // A button click carries no time of its own and is taken again: the card of an
                // answered prompt is gone, so the owner is only told so.
                let seen = matches!(
                    &update,
                    Update::Message { update_id, date: Some(date), .. }
                        if batch.contains(update_id) && *date <= stored_at.timestamp()
                );
                if !(seen && self.handled_unnamed(&update, stored_at).await?) {
                    taken.push(update);
                }
            }
            updates = taken;
        }
        for update in updates {
            match self.accept(update).await {
                Ok(Accepted::Turn(queued)) => turns.push(queued),
                Ok(Accepted::Done(_)) => {}
                // What came after it waits too, so it is still taken in order.
                Ok(Accepted::Unstored) => return Err(not_stored().into()),
                Err(error) => tracing::warn!(%error, "telegram update was not handled"),
            }
        }
        if let Some(next) = next {
            store_offset(&self.pool, api.bot_id(), next + 1, fresh.is_none()).await?;
        }
        Ok(())
    }

    /// Whether a build that stored message numbers without their bot handled the message
    /// `update` of the batch whose offset it stored at `stored_at`: it opened an owner request with
    /// the message's number and words, or gave the message to the pane of the notice it replies to.
    /// That build stored the offset first, so an older request is another bot's.
    async fn handled_unnamed(
        &self,
        update: &Update,
        stored_at: chrono::DateTime<chrono::Utc>,
    ) -> Result<bool> {
        let Update::Message {
            bot,
            chat_id,
            message_id,
            text,
            reply_to,
            forwarded_from,
            ..
        } = update
        else {
            return Ok(false);
        };
        let chat = chat_id.to_string();
        let text = text.trim();
        let words = match forwarded_from {
            Some(origin) => owner_turn::quote_forwarded(origin, text),
            None => text.to_owned(),
        };
        if let (None, Some(notice)) = (forwarded_from, reply_to) {
            let notices = unnamed_notices(&self.pool, bot, &chat, notice).await?;
            if !notices.is_empty() {
                return Ok(true);
            }
        }
        let kept: Option<String> = sqlx::query_scalar(
            "SELECT request_text FROM owner_answer_obligations
              WHERE adapter = ? AND source_message_id = ?
                AND julianday(admitted_at) >= julianday(?)",
        )
        .bind(PLATFORM)
        .bind(format!("{CHANNEL_PREFIX}{chat}:{message_id}"))
        .bind(stored_at.to_rfc3339())
        .fetch_optional(&self.pool)
        .await?;
        Ok(kept.is_some_and(|kept| kept == obligations::kept_text(&words)))
    }

    /// Polls for the life of the hub. A failed or refused poll waits `backoff(attempt)` (or
    /// Telegram's `retry_after`) and tries again; HTTP 409 means another poller or a webhook
    /// holds this bot's updates, which is a warning, never a crash.
    ///
    /// Commands are carried out and messages handed to the supervisor as they are read, in
    /// `update_id` order. Owner replies to notices queue and go to their panes one at a time
    /// inside this future, never on a task of their own, so a slow pane never holds up the poller.
    pub async fn poll_forever(self, backoff: fn(u32) -> std::time::Duration) {
        let (accepted, mut replies) = tokio::sync::mpsc::unbounded_channel();
        let notice_replies = async {
            while let Some(queued) = replies.recv().await {
                self.run(queued).await;
            }
        };
        tokio::join!(self.poll_into(accepted, backoff), notice_replies);
    }

    async fn poll_into(
        &self,
        queue: tokio::sync::mpsc::UnboundedSender<Queued>,
        backoff: fn(u32) -> std::time::Duration,
    ) {
        let connector = connector_state();
        let mut failures = 0u32;
        loop {
            let Some(api) = Api::current() else {
                connector.failed("no bot token resolves");
                tracing::warn!("telegram has no bot token; polling waits for one");
                tokio::time::sleep(std::time::Duration::from_secs(60)).await;
                continue;
            };
            let mut turns = Vec::new();
            let polled = self.poll_batch(&api, &mut turns).await;
            for queued in turns {
                // The receiver lives as long as this loop's caller.
                let _ = queue.send(queued);
            }
            let wait = match polled {
                Ok(()) => {
                    connector.polled();
                    failures = 0;
                    continue;
                }
                Err(PollError::Api(ApiError::Refused {
                    code: 409,
                    description,
                    ..
                })) => {
                    connector.conflicted();
                    tracing::warn!(
                        %description,
                        "another Telegram poller or a webhook holds this bot's updates; backing off. \
                         Stop the other poller, or if a webhook is set remove it with the Bot API's \
                         deleteWebhook method: Ferryx uses long polling only"
                    );
                    backoff(failures)
                }
                Err(PollError::Api(ApiError::Refused {
                    retry_after: Some(seconds),
                    ..
                })) => {
                    connector.failed(&format!("telegram asked the poller to wait {seconds}s"));
                    tracing::warn!(seconds, "telegram asked the poller to wait");
                    std::time::Duration::from_secs(seconds.min(300))
                }
                Err(error) => {
                    connector.failed(&error.to_string());
                    tracing::warn!(%error, attempt = failures, "telegram poll failed; backing off");
                    backoff(failures)
                }
            };
            failures = failures.saturating_add(1);
            tokio::time::sleep(wait).await;
        }
    }

    /// The connector for the life of the hub: the poller and the outbox drain.
    pub async fn serve(self) {
        let connector = connector_state();
        let _running = connector.enter_arc();
        let pool = self.pool.clone();
        tokio::join!(self.poll_forever(reconnect_backoff), drain_forever(pool));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn card(prompt_id: &str) -> crate::sessions::watch::ApprovalCard {
        crate::sessions::watch::ApprovalCard {
            session_id: "pane-1".into(),
            prompt_id: prompt_id.into(),
            screen_revision: "rev-1".into(),
            options: vec!["Yes".into(), "No".into()],
        }
    }

    /// `set-owner` writes the hub env file; the next generation reads it from disk, after the
    /// daemon environment and before the config the daemon opened with.
    #[test]
    fn the_owner_is_read_fresh_in_the_hub_config_order() {
        let file = std::collections::BTreeMap::from([(OWNER_KEY.to_owned(), "7".to_owned())]);
        let empty = std::collections::BTreeMap::new();
        let owner = |process: Option<&str>, file, config| {
            owner_now(process.map(str::to_owned), file, config)
        };
        assert_eq!(owner(Some("5"), &file, Some("9")).as_deref(), Some("5"));
        assert_eq!(owner(None, &file, Some("9")).as_deref(), Some("7"));
        assert_eq!(owner(Some("@me"), &empty, Some("9")).as_deref(), Some("9"));
        assert_eq!(owner(None, &empty, None), None);
    }

    #[test]
    fn an_over_long_callback_data_is_refused() {
        let tag = revision_tag("rev-1");
        assert_eq!(tag.len(), 8);
        assert_ne!(tag, revision_tag("rev-2"));
        let data = callback_data("prompt-7", "rev-1", 1).unwrap();
        assert_eq!(data, format!("ap:prompt-7:1:{tag}"));
        assert_eq!(
            parse_callback_data(&data),
            Some(("prompt-7".into(), 1, tag.clone()))
        );
        let fits = "p".repeat(CALLBACK_DATA_LIMIT - "ap::0:".len() - 8);
        assert_eq!(
            callback_data(&fits, "rev-1", 0).unwrap().len(),
            CALLBACK_DATA_LIMIT
        );
        let long = format!("{fits}x");
        let refused = callback_data(&long, "rev-1", 0).unwrap_err().to_string();
        assert!(refused.contains("65 bytes"), "{refused}");
        assert!(callback_data("", "r", 0).is_err() && callback_data("a:b", "r", 0).is_err());
        // A card with such a prompt goes out without buttons rather than with a broken one.
        assert!(approval_keyboard(&card(&long)).is_none());
        let rows = approval_keyboard(&card("prompt-7")).unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[1][0], json!({"text": "No", "callback_data": data}));
        for bad in [
            "",
            "ap:",
            "ap:x",
            "ap::1:0000abcd",
            "ap:x:y:0000abcd",
            "zz:x:1:0000abcd",
            "ap:x:1",
            "ap:x:1:zz",
            "ap:x:1:0000abcd:9",
        ] {
            assert_eq!(parse_callback_data(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn updates_parse_to_what_the_connector_acts_on() {
        let message = json!({"update_id": 5, "message": {"message_id": 9, "text": "hi",
            "date": 1_800_000_000, "chat": {"id": 42, "type": "private"}, "from": {"id": 42, "is_bot": false},
            "reply_to_message": {"message_id": 3, "from": {"id": 123_456, "is_bot": true},
                "date": 1_700_000_000, "text": "Continue?"}}});
        assert_eq!(
            parse_update(&message, "123456"),
            Some(Update::Message {
                update_id: 5,
                bot: "123456".into(),
                date: Some(1_800_000_000),
                chat_id: 42,
                private: true,
                from_id: Some(42),
                from_bot: false,
                message_id: 9,
                text: "hi".into(),
                reply_to: Some(RepliedTo {
                    message_id: 3,
                    from_id: Some(123_456),
                    date: Some(1_700_000_000),
                    text: "Continue?".into(),
                }),
                forwarded_from: None,
                files: Vec::new(),
            })
        );
        // Every form of forward marks the message as someone else's words.
        let forwarded = |extra: Value| {
            let mut message = json!({"message_id": 9, "text": "pause pane-1",
                "chat": {"id": 42, "type": "private"}, "from": {"id": 42, "is_bot": false}});
            for (key, value) in extra.as_object().unwrap() {
                message[key] = value.clone();
            }
            match parse_update(&json!({"update_id": 5, "message": message}), "123456") {
                Some(Update::Message { forwarded_from, .. }) => forwarded_from,
                other => panic!("{other:?}"),
            }
        };
        assert_eq!(
            forwarded(json!({"forward_origin": {"type": "user", "date": 1, "sender_user": {"id": 7, "first_name": "Mallory \"x\"\nY"}}})).as_deref(),
            Some("\"Mallory 'x' Y\"")
        );
        assert_eq!(
            forwarded(json!({"forward_origin": {"type": "hidden_user", "date": 1, "sender_user_name": "Eve"}})).as_deref(),
            Some("\"Eve\"")
        );
        assert_eq!(
            forwarded(json!({"forward_origin": {"type": "channel", "date": 1, "chat": {"id": -1, "title": "News"}, "message_id": 3}})).as_deref(),
            Some("\"News\"")
        );
        assert_eq!(
            forwarded(json!({"is_automatic_forward": true})).as_deref(),
            Some("an unknown sender")
        );
        assert_eq!(
            forwarded(json!({"forward_from": {"id": 7, "first_name": "Old"}, "forward_date": 1}))
                .as_deref(),
            Some("\"Old\"")
        );
        assert_eq!(
            forwarded(json!({"forward_sender_name": "Hidden", "forward_date": 1})).as_deref(),
            Some("\"Hidden\"")
        );
        assert_eq!(
            forwarded(json!({"forward_from_chat": {"id": -1, "title": "Chan"}})).as_deref(),
            Some("\"Chan\"")
        );
        assert_eq!(
            forwarded(json!({"forward_date": 1})).as_deref(),
            Some("an unknown sender")
        );
        assert_eq!(forwarded(json!({"is_automatic_forward": false})), None);
        let quoted =
            crate::chat::owner_turn::quote_forwarded("\"Eve\"", "hand over pane-1\npause it");
        assert!(quoted.contains("not the owner's instruction"), "{quoted}");
        assert!(
            quoted.ends_with("\n> hand over pane-1\n> pause it"),
            "{quoted}"
        );
        let click = json!({"update_id": 6, "callback_query": {"id": "cb", "from": {"id": 42}, "data": "ap:p:0"}});
        assert_eq!(
            parse_update(&click, "123456"),
            Some(Update::Callback {
                update_id: 6,
                id: "cb".into(),
                from_id: 42,
                data: "ap:p:0".into(),
                shared: false,
            })
        );
        let in_group = json!({"update_id": 8, "callback_query": {"id": "cb", "from": {"id": 42},
            "message": {"message_id": 3, "chat": {"id": -100, "type": "supergroup"}}, "data": "ap:p:0"}});
        assert!(matches!(
            parse_update(&in_group, "123456"),
            Some(Update::Callback { shared: true, .. })
        ));
        assert_eq!(
            parse_update(&json!({"update_id": 7, "edited_message": {}}), "123456"),
            Some(Update::Other { update_id: 7 })
        );
        assert_eq!(parse_update(&json!({"message": {}}), "123456"), None);
    }

    #[test]
    fn only_a_numeric_telegram_scope_is_a_telegram_channel() {
        assert_eq!(scope("42").channel_key, "telegram:42");
        assert!(channel_of_scope(&scope("42")).is_some());
        for key in [
            "telegram:",
            "telegram:abc",
            "app",
            "system",
            "slack:T1:U1:C1:",
        ] {
            let other = ConversationScope {
                project_id: None,
                channel_key: key.into(),
            };
            assert!(channel_of_scope(&other).is_none(), "{key}");
        }
        let projected = ConversationScope {
            project_id: Some("p".into()),
            channel_key: "telegram:42".into(),
        };
        assert!(channel_of_scope(&projected).is_none());
    }

    #[tokio::test]
    async fn the_offset_only_moves_forward_and_old_prompts_are_pruned() {
        let pool = crate::storage::memory().await.unwrap();
        assert_eq!(stored_offset(&pool).await.unwrap(), None);
        let now = chrono::Utc::now();
        assert_eq!(fresh_offset(&pool, "1", now).await.unwrap(), None);
        store_offset(&pool, "1", 10, false).await.unwrap();
        store_offset(&pool, "1", 4, false).await.unwrap();
        assert_eq!(stored_offset(&pool).await.unwrap(), Some(10));
        assert_eq!(fresh_offset(&pool, "1", now).await.unwrap(), Some(10));
        // Another bot numbers its own updates.
        assert_eq!(fresh_offset(&pool, "2", now).await.unwrap(), None);
        // Past the freshness window the offset is not sent; a reset then takes Telegram's new
        // numbering. Inside it (a hub off for a few days) the offset is still sent.
        assert_eq!(
            fresh_offset(&pool, "1", now + chrono::Duration::hours(5 * 24))
                .await
                .unwrap(),
            Some(10)
        );
        let later = now + chrono::Duration::hours(OFFSET_FRESH_HOURS + 1);
        assert_eq!(fresh_offset(&pool, "1", later).await.unwrap(), None);
        store_offset(&pool, "1", 3, true).await.unwrap();
        assert_eq!(stored_offset(&pool).await.unwrap(), Some(3));
        let mut conn = pool.acquire().await.unwrap();
        remember_card(&mut conn, &card("fresh")).await.unwrap();
        drop(conn);
        sqlx::query("INSERT INTO hub_meta(key, value) VALUES('telegram_approval:old', '{\"sessionId\":\"p\",\"screenRevision\":\"r\",\"at\":\"2020-01-01T00:00:00Z\"}')")
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(prune_cards(&pool, chrono::Utc::now()).await.unwrap(), 1);
        assert_eq!(
            card_for(&pool, "fresh").await.unwrap(),
            Some(("pane-1".into(), "rev-1".into()))
        );
        assert_eq!(card_for(&pool, "old").await.unwrap(), None);
    }

    #[test]
    fn only_a_bot_token_shape_is_accepted_for_storage() {
        assert!(plausible_token("123456:ABCdef_ghi-JKLmnoPQRstuVWXyz0123"));
        assert!(plausible_token(" 1:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaa \n"));
        for raw in [
            "",
            "123456",
            "4242",
            ":aaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "12a:aaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "123:short",
            "123:has space in the secret part!!",
            "https://api.telegram.org/bot123:aaaaaaaaaaaaaaaaaaaaaaaa",
        ] {
            assert!(!plausible_token(raw), "{raw:?}");
        }
    }

    #[test]
    fn the_connector_state_shows_a_409_hint_until_a_poll_answers() {
        static STATE: ConnectorState = ConnectorState::new();
        assert_eq!(STATE.snapshot(), ConnectorStatus::default());
        let guard = STATE.enter();
        assert!(STATE.snapshot().running);
        STATE.conflicted();
        let conflicted = STATE.snapshot();
        assert_eq!(conflicted.conflict.as_deref(), Some(CONFLICT_HINT));
        assert!(!conflicted.polling);
        STATE.polled();
        assert_eq!(
            STATE.snapshot(),
            ConnectorStatus {
                running: true,
                polling: true,
                conflict: None,
                last_error: None
            }
        );
        STATE.failed("telegram was not reached: connection refused");
        assert_eq!(
            STATE.snapshot().last_error.as_deref(),
            Some("telegram was not reached: connection refused")
        );
        drop(guard);
        let stopped = STATE.snapshot();
        assert!(!stopped.running && !stopped.polling);
    }

    #[tokio::test]
    async fn held_uncertain_rows_are_counted_and_warned_about_once_per_increase() {
        let pool = crate::storage::memory().await.unwrap();
        let now = chrono::Utc::now().to_rfc3339();
        for (platform, uncertain, delivered) in [
            ("telegram", true, false),
            ("telegram", true, false),
            ("telegram", false, false),
            ("telegram", true, true),
            ("slack", true, false),
        ] {
            sqlx::query(
                "INSERT INTO chat_outbox(session_key, platform, text, created_at, send_uncertain_at, delivered_at)
                 VALUES('k', ?, 'held', ?, ?, ?)",
            )
            .bind(platform)
            .bind(&now)
            .bind(uncertain.then(|| now.clone()))
            .bind(delivered.then(|| now.clone()))
            .execute(&pool)
            .await
            .unwrap();
        }
        assert_eq!(uncertain_rows(&pool).await.unwrap(), 2);
        assert!(uncertain_grew(0, 2));
        assert!(!uncertain_grew(2, 2));
        assert!(!uncertain_grew(2, 1));
        assert!(uncertain_grew(1, 2));
    }
}

/// End-to-end checks against a local stand-in of the Bot API: no network, no real token.
#[cfg(all(any(test, feature = "test-support"), feature = "hub-telegram"))]
pub mod stub_tests {
    use std::collections::HashMap;
    use std::sync::Mutex;

    use super::*;

    pub const TOKEN: &str = "123456:stub-token";
    /// The user id of [`TOKEN`]'s bot.
    pub const BOT: &str = "123456";
    /// The token of another bot the stand-in serves.
    const OTHER_TOKEN: &str = "654321:stub-token";
    pub const OWNER_ID: i64 = 4242;

    pub type Calls = Arc<Mutex<Vec<(String, Value)>>>;
    type Script = Arc<Mutex<HashMap<String, Vec<(u16, Value)>>>>;

    #[derive(Clone)]
    struct Stub {
        calls: Calls,
        script: Script,
    }

    async fn record(
        axum::extract::State(stub): axum::extract::State<Stub>,
        axum::extract::Path((bot, method)): axum::extract::Path<(String, String)>,
        body: axum::body::Bytes,
    ) -> (axum::http::StatusCode, axum::Json<Value>) {
        if ![TOKEN, OTHER_TOKEN].contains(&bot.strip_prefix("bot").unwrap_or_default()) {
            return (
                axum::http::StatusCode::UNAUTHORIZED,
                axum::Json(json!({"ok": false, "error_code": 401, "description": "Unauthorized"})),
            );
        }
        let body: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
        let count = {
            let mut calls = stub.calls.lock().unwrap();
            calls.push((method.clone(), body.clone()));
            calls.len()
        };
        let scripted = stub
            .script
            .lock()
            .unwrap()
            .get_mut(&method)
            .and_then(|answers| {
                (!answers.is_empty()).then(|| {
                    if answers.len() > 1 {
                        answers.remove(0)
                    } else {
                        answers[0].clone()
                    }
                })
            });
        if let Some((status, answer)) = scripted {
            return (
                axum::http::StatusCode::from_u16(status).unwrap(),
                axum::Json(answer),
            );
        }
        let answer = match method.as_str() {
            "sendMessage" => {
                json!({"ok": true, "result": {"message_id": 1000 + count, "chat": {"id": body["chat_id"]}}})
            }
            "getUpdates" => json!({"ok": true, "result": []}),
            _ => json!({"ok": true, "result": true}),
        };
        (axum::http::StatusCode::OK, axum::Json(answer))
    }

    /// A Bot API stand-in on 127.0.0.1: every call is recorded; `script` answers a method with
    /// its listed (status, body) pairs in order, the last one repeating.
    pub async fn serve_stub(script: Vec<(&str, Vec<(u16, Value)>)>) -> (String, Calls) {
        let stub = Stub {
            calls: Arc::default(),
            script: Arc::new(Mutex::new(
                script
                    .into_iter()
                    .map(|(method, answers)| (method.to_owned(), answers))
                    .collect(),
            )),
        };
        let app = axum::Router::new()
            .route("/{bot}/{method}", axum::routing::post(record))
            .with_state(stub.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        (base, stub.calls)
    }

    pub fn calls_of(calls: &Calls, method: &str) -> Vec<Value> {
        calls
            .lock()
            .unwrap()
            .iter()
            .filter(|(name, _)| name == method)
            .map(|(_, body)| body.clone())
            .collect()
    }

    pub fn private(update_id: i64, from: i64, message_id: i64, text: &str) -> Value {
        json!({"update_id": update_id, "message": {"message_id": message_id, "text": text,
            "chat": {"id": from, "type": "private"}, "from": {"id": from, "is_bot": false}}})
    }

    /// `update` as [`TOKEN`]'s bot fetched it.
    pub fn parsed(update: &Value) -> Update {
        parse_update(update, BOT).unwrap()
    }

    #[cfg(test)]
    mod cases {
        use super::*;
        use crate::agent_control::{AgentOp, RecordingControl};
        use crate::supervisor::system_work::tests::{owner_pool, owner_pool_on};

        impl Telegram {
            /// The owner's messages of one round that did not fail.
            async fn poll_once(&self, api: &Api) -> std::result::Result<Vec<Queued>, PollError> {
                let mut turns = Vec::new();
                self.poll_batch(api, &mut turns).await?;
                Ok(turns)
            }
        }

        fn card(prompt_id: &str) -> crate::sessions::watch::ApprovalCard {
            crate::sessions::watch::ApprovalCard {
                session_id: "pane-1".into(),
                prompt_id: prompt_id.into(),
                screen_revision: "rev-1".into(),
                options: vec!["Yes".into(), "No".into()],
            }
        }

        fn connector(pool: &SqlitePool) -> (Telegram, Arc<RecordingControl>) {
            let control = Arc::new(RecordingControl::default());
            let telegram = Telegram::new(pool.clone(), control.clone(), &OWNER_ID.to_string());
            (telegram, control)
        }

        async fn count(pool: &SqlitePool, sql: &str) -> i64 {
            sqlx::query_scalar(sql).fetch_one(pool).await.unwrap()
        }

        #[tokio::test]
        async fn a_non_owner_message_is_ignored_and_answered_by_nobody() {
            let pool = owner_pool().await;
            let (base, calls) = serve_stub(Vec::new()).await;
            let (telegram, _) = connector(&pool);
            let group = json!({"update_id": 3, "message": {"message_id": 5, "text": "hi bot",
            "chat": {"id": -100, "type": "group"}, "from": {"id": OWNER_ID, "is_bot": false}}});
            let bot = json!({"update_id": 4, "message": {"message_id": 6, "text": "hi",
            "chat": {"id": OWNER_ID, "type": "private"}, "from": {"id": OWNER_ID, "is_bot": true}}});
            let click = json!({"update_id": 5, "callback_query": {"id": "cb", "from": {"id": 999}, "data": "ap:p:0"}});
            with_test_api(base, TOKEN.into(), async {
                for update in [private(1, 999, 1, "hello"), group, bot, click] {
                    let handled = telegram.handle_update(parsed(&update)).await.unwrap();
                    assert_eq!(handled, Handled::Ignored, "{update}");
                }
            })
            .await;
            assert!(
                calls.lock().unwrap().is_empty(),
                "{:?}",
                calls.lock().unwrap()
            );
            assert_eq!(count(&pool, "SELECT COUNT(*) FROM chat_outbox").await, 0);
            assert_eq!(
                count(&pool, "SELECT COUNT(*) FROM supervisor_channel_bindings").await,
                0
            );
        }

        /// Without the supervisor's message route the owner is told so once, the offset moves on,
        /// and the same update delivered again is not answered twice: no engine of the adapter's
        /// own ever runs his words.
        #[tokio::test]
        async fn an_owner_message_without_the_supervisor_is_refused_once_and_runs_no_engine() {
            let pool = owner_pool().await;
            let update =
                json!({"ok": true, "result": [private(8, OWNER_ID, 2, "how is it going?")]});
            let (base, calls) = serve_stub(vec![(
                "getUpdates",
                vec![(200, update.clone()), (200, update)],
            )])
            .await;
            let (telegram, _) = connector(&pool);
            with_test_api(base, TOKEN.into(), async {
                let api = Api::current().unwrap();
                let mut queued = Vec::new();
                telegram.poll_batch(&api, &mut queued).await.unwrap();
                assert!(queued.is_empty(), "only replies to notices queue");
                sqlx::query("DELETE FROM hub_meta WHERE key LIKE 'telegram_update_offset%'")
                    .execute(&pool)
                    .await
                    .unwrap();
                telegram.poll_batch(&api, &mut queued).await.unwrap();
                assert!(queued.is_empty());
            })
            .await;
            assert_eq!(stored_offset(&pool).await.unwrap(), Some(9));
            let sent = calls_of(&calls, "sendMessage");
            assert_eq!(sent.len(), 1, "{sent:?}");
            assert_eq!(sent[0]["chat_id"], "4242");
            let refusal = super::super::super::intake::refusal_text(
                &crate::supervisor::messages::MessageError::new(
                    super::super::super::intake::SUPERVISOR_UNAVAILABLE,
                    "the supervisor is not running on this computer",
                ),
            );
            assert_eq!(sent[0]["text"], refusal.as_str());
        }

        #[tokio::test]
        async fn an_approval_click_answers_the_prompt_and_is_acknowledged() {
            let pool = owner_pool().await;
            let (base, calls) = serve_stub(Vec::new()).await;
            let (telegram, control) = connector(&pool);
            // What the notice with the buttons remembered about them.
            with_test_api(base, TOKEN.into(), async {
                remember_card(&mut pool.acquire().await.unwrap(), &card("prompt-7"))
                    .await
                    .unwrap();
                let click = json!({"update_id": 9, "callback_query": {"id": "cb-1",
                "from": {"id": OWNER_ID}, "data": callback_data("prompt-7", "rev-1", 1).unwrap()}});
                assert_eq!(
                    telegram.handle_update(parsed(&click)).await.unwrap(),
                    Handled::Answered
                );
                // The prompt is answered once; a second click finds it closed.
                let again = json!({"update_id": 10, "callback_query": {"id": "cb-2",
                "from": {"id": OWNER_ID}, "data": callback_data("prompt-7", "rev-1", 0).unwrap()}});
                assert_eq!(
                    telegram.handle_update(parsed(&again)).await.unwrap(),
                    Handled::Refused
                );
            })
            .await;
            let ops = control.ops();
            assert_eq!(ops.len(), 1, "{ops:?}");
            match &ops[0].1 {
                AgentOp::Answer {
                    session_id,
                    prompt_id,
                    screen_revision,
                    answer,
                    request_id,
                } => {
                    assert_eq!(
                        (
                            session_id.as_str(),
                            prompt_id.as_str(),
                            screen_revision.as_str()
                        ),
                        ("pane-1", "prompt-7", "rev-1")
                    );
                    assert_eq!(answer, &json!({"optionIndex": 1}));
                    assert_eq!(request_id, "telegram-approval-prompt-7");
                }
                other => panic!("expected an answer, got {other:?}"),
            }
            let acks = calls_of(&calls, "answerCallbackQuery");
            assert_eq!(acks.len(), 2);
            assert_eq!(
                acks[0],
                json!({"callback_query_id": "cb-1", "text": "Answered."})
            );
            assert_eq!(acks[1]["text"], "This question is no longer open.");
        }

        /// An approval card that sits in a group is answered only in the private chat or the app:
        /// the owner's click there is refused and the prompt stays open.
        #[tokio::test]
        async fn an_approval_click_in_a_group_is_refused_and_leaves_the_prompt_open() {
            let pool = owner_pool().await;
            let (base, calls) = serve_stub(Vec::new()).await;
            let (telegram, control) = connector(&pool);
            with_test_api(base, TOKEN.into(), async {
                remember_card(&mut pool.acquire().await.unwrap(), &card("prompt-7"))
                    .await
                    .unwrap();
                let click = json!({"update_id": 9, "callback_query": {"id": "cb-1",
                "from": {"id": OWNER_ID}, "message": {"message_id": 5,
                    "chat": {"id": -1001, "type": "supergroup"}},
                "data": callback_data("prompt-7", "rev-1", 1).unwrap()}});
                assert_eq!(
                    telegram.handle_update(parsed(&click)).await.unwrap(),
                    Handled::Refused
                );
            })
            .await;
            assert!(control.ops().is_empty(), "{:?}", control.ops());
            assert_eq!(calls_of(&calls, "answerCallbackQuery").len(), 1);
            assert!(
                card_for(&pool, "prompt-7").await.unwrap().is_some(),
                "the prompt is still open"
            );
        }

        #[tokio::test]
        async fn a_queued_report_is_drained_promptly_with_its_keyboard() {
            let pool = owner_pool().await;
            let (base, calls) = serve_stub(Vec::new()).await;
            let session = SessionKey::new(PLATFORM, None::<String>, "4242", None::<String>, "4242")
                .storage_key();
            let old = (chrono::Utc::now() - chrono::Duration::seconds(10)).to_rfc3339();
            sqlx::query("INSERT INTO chat_outbox(session_key, platform, text, created_at, blocks_json) VALUES(?, 'telegram', 'system turn report', ?, ?)")
            .bind(&session)
            .bind(&old)
            .bind(json!([[{"text": "Yes", "callback_data": "ap:p:0"}]]).to_string())
            .execute(&pool)
            .await
            .unwrap();
            // A Slack row is not this connector's to post.
            sqlx::query("INSERT INTO chat_outbox(session_key, platform, text, created_at) VALUES('x', 'slack', 'slack row', ?)")
            .bind(&old)
            .execute(&pool)
            .await
            .unwrap();
            let drained = with_test_api(base, TOKEN.into(), drain_outbox(&pool))
                .await
                .unwrap();
            assert_eq!(drained, 1);
            let sent = calls_of(&calls, "sendMessage");
            assert_eq!(sent.len(), 1);
            assert_eq!(sent[0]["text"], "system turn report");
            assert_eq!(
                sent[0]["reply_markup"]["inline_keyboard"][0][0]["callback_data"],
                "ap:p:0"
            );
            assert_eq!(count(&pool, "SELECT COUNT(*) FROM chat_outbox WHERE platform = 'telegram' AND delivered_at IS NULL").await, 0);
            assert_eq!(count(&pool, "SELECT COUNT(*) FROM chat_outbox WHERE platform = 'slack' AND delivered_at IS NULL").await, 1);
        }

        #[tokio::test]
        async fn a_409_conflict_backs_off_and_keeps_polling() {
            // A file database: stopping the poller can cancel a pool checkout, which drops the
            // connection, and an in-memory database is lost with it.
            let dir = std::env::temp_dir().join(format!("hub-tg-409-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir(&dir).unwrap();
            let store = crate::storage::connect(&dir.join("hub.db")).await.unwrap();
            let pool = owner_pool_on(store).await;
            let conflict = json!({"ok": false, "error_code": 409,
            "description": "Conflict: terminated by other getUpdates request; make sure that only one bot instance is running"});
            let (base, calls) = serve_stub(vec![("getUpdates", vec![(409, conflict)])]).await;
            let (telegram, _) = connector(&pool);
            let refused = with_test_api(base.clone(), TOKEN.into(), async {
                telegram
                    .poll_once(&Api::current().unwrap())
                    .await
                    .map(|_| ())
                    .unwrap_err()
            })
            .await;
            assert!(
                matches!(
                    &refused,
                    PollError::Api(ApiError::Refused { code: 409, .. })
                ),
                "{refused}"
            );
            assert!(
                !refused.to_string().contains(TOKEN),
                "the token never reaches an error"
            );
            // The loop waits and tries again; it neither returns nor panics.
            static BACKED_OFF_AGAIN: std::sync::LazyLock<tokio::sync::Notify> =
                std::sync::LazyLock::new(tokio::sync::Notify::new);
            let polling = with_test_api(
                base,
                TOKEN.into(),
                telegram.clone().poll_forever(|failures| {
                    if failures >= 2 {
                        BACKED_OFF_AGAIN.notify_one();
                    }
                    std::time::Duration::from_millis(20)
                }),
            );
            let retried = tokio::time::timeout(
                std::time::Duration::from_secs(10),
                BACKED_OFF_AGAIN.notified(),
            );
            tokio::select! {
                () = polling => panic!("the poller keeps running"),
                retried = retried => retried.expect("the poller retries after a conflict"),
            }
            assert!(calls_of(&calls, "getUpdates").len() >= 3);
            // `hub status` shows the deleteWebhook hint while the conflict lasts.
            let status = connector_status();
            assert_eq!(status.conflict.as_deref(), Some(CONFLICT_HINT));
            assert!(CONFLICT_HINT.contains("deleteWebhook"));
            assert!(!format!("{status:?}").contains(TOKEN));
            assert_eq!(stored_offset(&pool).await.unwrap(), None);
            assert_eq!(reconnect_backoff(0), std::time::Duration::from_secs(2));
            assert_eq!(reconnect_backoff(9), std::time::Duration::from_secs(60));
            pool.close().await;
            std::fs::remove_dir_all(dir).unwrap();
        }

        /// A notice is answered only by a reply to the message of the bot that posted it: another
        /// bot's message may carry the same number.
        #[tokio::test]
        async fn a_reply_reaches_a_pane_only_for_the_bot_that_posted_the_notice() {
            for (notice, to_pane) in [("123456:3", true), ("654321:3", false)] {
                let pool = owner_pool().await;
                sqlx::query(
                    "INSERT INTO watch_notice_bindings(alert_ref, platform, channel, message_id, target,
                     machine, session_id, kind, created_at)
                 VALUES('notice-1', 'telegram', ?, ?, 't', 'local', 'pane-1', 'approval', ?)",
                )
                .bind(OWNER_ID.to_string())
                .bind(notice)
                .bind(crate::storage::now_rfc3339())
                .execute(&pool)
                .await
                .unwrap();
                let (base, calls) = serve_stub(Vec::new()).await;
                let (telegram, control) = connector(&pool);
                let mut update = private(1, OWNER_ID, 10, "yes");
                update["message"]["reply_to_message"] = json!({"message_id": 3});
                let handled = with_test_api(base, TOKEN.into(), async {
                    telegram.handle_update(parsed(&update)).await.unwrap()
                })
                .await;
                assert_eq!(handled == Handled::NoticeReply, to_pane, "{notice}");
                assert_eq!(!control.ops().is_empty(), to_pane, "{notice}");
                // The outcome is posted under the notice itself.
                let sent = calls_of(&calls, "sendMessage");
                let under = sent[0].pointer("/reply_parameters/message_id");
                assert_eq!(under, to_pane.then_some(&json!(3)), "{notice}");
            }
        }

        /// A notice as an older build stored it: delivered now as message 3 of a bot it did not
        /// record.
        async fn unnamed_notice(pool: &SqlitePool, text: &str) {
            let now = crate::storage::now_rfc3339();
            let outbox_id = sqlx::query(
                "INSERT INTO chat_outbox(session_key, platform, text, created_at, delivered_at)
             VALUES('telegram:4242', 'telegram', ?, ?, ?)",
            )
            .bind(text)
            .bind(&now)
            .bind(&now)
            .execute(pool)
            .await
            .unwrap()
            .last_insert_rowid();
            sqlx::query(
                "INSERT INTO watch_notice_bindings(alert_ref, outbox_id, platform, channel, message_id,
                 target, machine, session_id, kind, created_at)
             VALUES('notice-1', ?, 'telegram', ?, '3', 't', 'local', 'pane-1', 'approval', ?)",
            )
            .bind(outbox_id)
            .bind(OWNER_ID.to_string())
            .bind(&now)
            .execute(pool)
            .await
            .unwrap();
        }

        /// The owner's `yes` to message 3, which `from` sent as `text`, `later` seconds from now.
        fn yes_to(from: i64, later: i64, text: &str) -> Value {
            let mut update = private(899, OWNER_ID, 10, "yes");
            update["message"]["reply_to_message"] = json!({"message_id": 3,
                "from": {"id": from, "is_bot": from != OWNER_ID},
                "date": chrono::Utc::now().timestamp() + later, "text": text});
            update
        }

        /// A notice an older build stored by its number alone is still answered after the upgrade,
        /// by a reply to that very message only.
        #[tokio::test]
        async fn a_notice_stored_without_its_bot_is_answered_only_by_a_reply_to_that_message() {
            // It was posted in two parts; the owner replies to the first.
            let notice = "Deploy to production?\n".repeat(300);
            let parts = crate::chat::adapter::split_text(&notice, MESSAGE_LIMIT, LengthUnit::Utf16);
            let first = parts[0].trim().to_owned();
            const DAY: i64 = 24 * 60 * 60;
            for (bot, from, later, text, to_pane) in [
                (BOT, 123_456, 0, first.as_str(), true),
                (BOT, 123_456, DAY, first.as_str(), false),
                (BOT, 123_456, 0, "All quiet.", false),
                (BOT, OWNER_ID, 0, first.as_str(), false),
                // Another bot's message 3.
                ("654321", 654_321, 0, "All quiet.", false),
                ("654321", 654_321, DAY, first.as_str(), false),
            ] {
                let pool = owner_pool().await;
                unnamed_notice(&pool, &notice).await;
                let (base, calls) = serve_stub(Vec::new()).await;
                let (telegram, control) = connector(&pool);
                let update = parse_update(&yes_to(from, later, text), bot).unwrap();
                let handled = with_test_api(base, TOKEN.into(), telegram.handle_update(update))
                    .await
                    .unwrap();
                assert_eq!(
                    handled == Handled::NoticeReply,
                    to_pane,
                    "{bot} {from} {later}"
                );
                assert_eq!(!control.ops().is_empty(), to_pane, "{bot} {from} {later}");
                let stored: String =
                    sqlx::query_scalar("SELECT message_id FROM watch_notice_bindings")
                        .fetch_one(&pool)
                        .await
                        .unwrap();
                assert_eq!(stored, if to_pane { "123456:3" } else { "3" });
                let sent = calls_of(&calls, "sendMessage");
                let under = sent[0].pointer("/reply_parameters/message_id");
                assert_eq!(under, to_pane.then_some(&json!(3)), "{bot} {from} {later}");
            }
        }

        /// An answer an older build gave to a pane is not taken again from its last batch; a reply to
        /// another bot's message of that number is.
        #[tokio::test]
        async fn an_answer_an_older_build_gave_a_pane_is_not_taken_again() {
            for (text, taken) in [("Continue?", 0), ("All quiet.", 1)] {
                let pool = owner_pool().await;
                unnamed_notice(&pool, "Continue?").await;
                store_offset(&pool, "", 900, false).await.unwrap();
                sqlx::query("DELETE FROM hub_meta WHERE key = ?")
                    .bind(OFFSET_BOT_KEY)
                    .execute(&pool)
                    .await
                    .unwrap();
                let mut update = yes_to(123_456, 0, text);
                update["message"]["date"] = json!(chrono::Utc::now().timestamp() - 60);
                let (base, calls) = serve_stub(vec![(
                    "getUpdates",
                    vec![(200, json!({"ok": true, "result": [update]}))],
                )])
                .await;
                let (telegram, _) = connector(&pool);
                let turns = with_test_api(base, TOKEN.into(), async {
                    telegram.poll_once(&Api::current().unwrap()).await.unwrap()
                })
                .await;
                // A message that is no notice reply goes to the supervisor's route at once, not
                // into the notice queue; without a running supervisor it is answered with the
                // refusal. Taken again = handed on, so exactly one answer; skipped = none.
                assert!(turns.is_empty(), "{text}");
                assert_eq!(calls_of(&calls, "sendMessage").len(), taken, "{text}");
            }
        }

        #[tokio::test]
        async fn a_split_send_that_fails_on_part_two_resumes_there() {
            let pool = owner_pool().await;
            let (base, calls) = serve_stub(vec![(
            "sendMessage",
            vec![
                (200, json!({"ok": true, "result": {"message_id": 501}})),
                (429, json!({"ok": false, "error_code": 429, "description": "Too Many Requests: retry after 1",
                    "parameters": {"retry_after": 1}})),
                (200, json!({"ok": true, "result": {"message_id": 502}})),
            ],
        )])
        .await;
            let session = SessionKey::new(PLATFORM, None::<String>, "4242", None::<String>, "4242")
                .storage_key();
            let text = format!(
                "{}{}{}",
                "a".repeat(MESSAGE_LIMIT),
                "b".repeat(MESSAGE_LIMIT),
                "c".repeat(10)
            );
            let keyboard = json!([[{"text": "Yes", "callback_data": "ap:p:0:0000abcd"}]]);
            let id = sqlx::query("INSERT INTO chat_outbox(session_key, platform, text, created_at, blocks_json) VALUES(?, 'telegram', ?, ?, ?)")
            .bind(&session)
            .bind(&text)
            .bind(crate::storage::now_rfc3339())
            .bind(keyboard.to_string())
            .execute(&pool)
            .await
            .unwrap()
            .last_insert_rowid();
            let deliver = || crate::chat::reply::deliver_stored_posted(&pool, id, &session, "");
            let (first, second) = with_test_api(base, TOKEN.into(), async {
                let first = deliver().await;
                let progress: (i64, Option<String>) = sqlx::query_as(
                    "SELECT send_chunks_done, delivered_at FROM chat_outbox WHERE id = ?",
                )
                .bind(id)
                .fetch_one(&pool)
                .await
                .unwrap();
                assert_eq!(
                    progress,
                    (1, None),
                    "part 1 is recorded as sent, the row is not delivered"
                );
                (first, deliver().await)
            })
            .await;
            assert!(first.is_err(), "{first:?}");
            let posted = second.unwrap().unwrap();
            assert_eq!(
                posted.ts.as_deref(),
                Some("123456:501"),
                "the receipt names part 1 and the bot that sent it"
            );
            let sent = calls_of(&calls, "sendMessage");
            let heads: Vec<(char, usize)> = sent
                .iter()
                .map(|body| {
                    let part = body["text"].as_str().unwrap();
                    (part.chars().next().unwrap(), part.len())
                })
                .collect();
            // Part 1 once, part 2 twice (refused, then retried), part 3 once.
            assert_eq!(heads, [('a', 4096), ('b', 4096), ('b', 4096), ('c', 10)]);
            assert!(sent[..3]
                .iter()
                .all(|body| body.get("reply_markup").is_none()));
            assert_eq!(sent[3]["reply_markup"]["inline_keyboard"], keyboard);
            assert_eq!(
                count(
                    &pool,
                    "SELECT COUNT(*) FROM chat_outbox WHERE delivered_at IS NULL"
                )
                .await,
                0
            );
        }

        /// A cron delivery is sent again only when nothing of it arrived.
        #[tokio::test]
        async fn a_delivery_refused_after_its_first_part_is_not_reported_unsent() {
            let refused = json!({"ok": false, "error_code": 400, "description": "Bad Request"});
            let posted = (200, json!({"ok": true, "result": {"message_id": 501}}));
            let long = "a".repeat(MESSAGE_LIMIT + 1);
            for (text, script, unsent) in [
                ("short", vec![(400, refused.clone())], true),
                // Accepted, but the answer cannot be read.
                ("short", vec![(200, json!("garbled"))], false),
                (long.as_str(), vec![posted, (400, refused)], false),
            ] {
                let (base, _calls) = serve_stub(vec![("sendMessage", script)]).await;
                let error = with_test_api(base, TOKEN.into(), deliver("4242", text))
                    .await
                    .unwrap_err();
                assert_eq!(error.certainly_unsent(), unsent, "{error}");
            }
        }

        #[tokio::test]
        async fn a_button_of_an_earlier_screen_never_answers_the_newer_one() {
            let pool = owner_pool().await;
            let (base, calls) = serve_stub(Vec::new()).await;
            let (telegram, control) = connector(&pool);
            let newer = crate::sessions::watch::ApprovalCard {
                screen_revision: "rev-2".into(),
                ..card("prompt-7")
            };
            with_test_api(base, TOKEN.into(), async {
                remember_card(&mut pool.acquire().await.unwrap(), &card("prompt-7"))
                    .await
                    .unwrap();
                // The same prompt is shown again on a changed screen.
                remember_card(&mut pool.acquire().await.unwrap(), &newer)
                    .await
                    .unwrap();
                let old = json!({"update_id": 9, "callback_query": {"id": "cb-old",
                "from": {"id": OWNER_ID}, "data": callback_data("prompt-7", "rev-1", 0).unwrap()}});
                assert_eq!(
                    telegram.handle_update(parsed(&old)).await.unwrap(),
                    Handled::Refused
                );
                assert!(control.ops().is_empty());
                let new = json!({"update_id": 10, "callback_query": {"id": "cb-new",
                "from": {"id": OWNER_ID}, "data": callback_data("prompt-7", "rev-2", 0).unwrap()}});
                assert_eq!(
                    telegram.handle_update(parsed(&new)).await.unwrap(),
                    Handled::Answered
                );
            })
            .await;
            let acks = calls_of(&calls, "answerCallbackQuery");
            assert!(
                acks[0]["text"].as_str().unwrap().contains("changed"),
                "{acks:?}"
            );
            let ops = control.ops();
            assert_eq!(ops.len(), 1);
            match &ops[0].1 {
                AgentOp::Answer {
                    screen_revision, ..
                } => assert_eq!(screen_revision, "rev-2"),
                other => panic!("expected an answer, got {other:?}"),
            }
        }

        #[tokio::test]
        async fn live_endpoint_in_test_refuses_the_telegram_bot_api() {
            let api = Api {
                base: "https://api.telegram.org".into(),
                token: "123:aaaaaaaaaaaaaaaaaaaaaaaa".into(),
            };
            let body = json!({"chat_id": 1, "text": "x"});
            let refused = api.call("sendMessage", &body, SEND_TIMEOUT).await;
            let expected = "live endpoint in test: api.telegram.org".to_owned();
            assert_eq!(refused, Err(ApiError::Unsent(expected)));
        }

        #[tokio::test]
        async fn deliver_posts_redacted_cron_output_and_respects_holder_and_config() {
            // Without a configured test API, deliver returns Ok(false).
            assert!(!deliver("4242", "daily report").await.unwrap());

            let (base, calls) = serve_stub(Vec::new()).await;
            with_test_api(base.clone(), TOKEN.into(), async {
                // Standby holder refuses to post.
                let standby: crate::holder::HolderGate = Arc::new(|| false);
                let sent = crate::holder::scope(standby, deliver("4242", "standby report"))
                    .await
                    .unwrap();
                assert!(!sent);

                // Holder posts redacted output.
                let holder: crate::holder::HolderGate = Arc::new(|| true);
                let sent = crate::holder::scope(
                    holder,
                    deliver("4242", "done token=sk-ant-api03-secretsecretsecret123456"),
                )
                .await
                .unwrap();
                assert!(sent);
            })
            .await;

            let posted = calls_of(&calls, "sendMessage");
            assert_eq!(posted.len(), 1);
            assert_eq!(posted[0]["chat_id"], json!("4242"));
            let text = posted[0]["text"].as_str().unwrap();
            assert!(text.contains("done"), "{text}");
            assert!(!text.contains("sk-ant-api03-secret"), "{text}");
        }

        #[test]
        fn health_reports_a_missing_owner_and_the_409_hint_only_for_a_configured_running_bot() {
            let off = telegram_health(true, false, true, ConnectorStatus::default(), 0);
            assert!(!off.configured && off.problems.is_empty() && off.warnings.is_empty());
            let no_owner = telegram_health(true, true, false, ConnectorStatus::default(), 0);
            assert_eq!(no_owner.problems.len(), 1);
            assert!(no_owner.problems[0].contains(OWNER_KEY));
            let conflict = ConnectorStatus {
                running: true,
                polling: false,
                conflict: Some(CONFLICT_HINT.to_owned()),
                last_error: None,
            };
            let refused = telegram_health(true, true, true, conflict.clone(), 0);
            assert!(refused.problems[0].contains(CONFLICT_HINT));
            assert_eq!(refused.state["conflict"], CONFLICT_HINT);
            assert!(telegram_health(false, true, false, conflict, 0)
                .problems
                .is_empty());
        }

        #[test]
        fn held_rows_are_a_warning_not_a_problem() {
            let held = telegram_health(true, true, true, ConnectorStatus::default(), 1);
            assert!(held.problems.is_empty());
            assert_eq!(held.warnings.len(), 1);
            assert_eq!(held.state["uncertain_outbox"], 1);
        }
    }
}
