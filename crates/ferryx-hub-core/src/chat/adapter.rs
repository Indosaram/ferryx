//! What differs between messengers, and nothing else. The outbox ([`super::reply`]), notices and
//! owner replies ask the adapter registered for a platform; a platform with no adapter here has
//! no messenger.
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, OnceLock};

use std::collections::BTreeMap;

use async_trait::async_trait;
use serde_json::Value;
use sqlx::SqlitePool;

use super::notice::ApprovalCard;
use super::router::ProfileRouter;
use super::session::SessionKey;
use crate::agent_control::AgentControl;
use crate::config::HubConfig;
use crate::error::{HubError, Result};
use crate::supervisor::scope::ConversationScope;
use crate::supervisor::ChannelProvider;

/// What a messenger can do; the shared code uses only these to decide how to deliver.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Abilities {
    /// Approval options can be posted as buttons; without them they are numbered.
    pub buttons: bool,
    /// The longest one message may be, counted in [`Abilities::unit`].
    pub max_text: usize,
    pub unit: LengthUnit,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LengthUnit {
    Bytes,
    Chars,
    Utf16,
}

impl LengthUnit {
    fn of(self, ch: char) -> usize {
        match self {
            Self::Bytes => ch.len_utf8(),
            Self::Chars => 1,
            Self::Utf16 => ch.len_utf16(),
        }
    }
}

/// Splits `text` into parts of at most `max` units, at the last line break of a full part when
/// one is in its second half, else exactly at the limit. Blank parts are dropped.
pub fn split_text(text: &str, max: usize, unit: LengthUnit) -> Vec<String> {
    let measure = |part: &str| part.chars().map(|ch| unit.of(ch)).sum::<usize>();
    let mut parts = Vec::new();
    let mut current = String::new();
    let mut units = 0usize;
    for ch in text.chars() {
        let width = unit.of(ch);
        if units + width > max {
            match current.rfind('\n').filter(|at| *at > current.len() / 2) {
                Some(at) => {
                    let rest = current[at + 1..].to_owned();
                    current.truncate(at);
                    parts.push(std::mem::take(&mut current));
                    units = measure(&rest);
                    current = rest;
                }
                None => {
                    parts.push(std::mem::take(&mut current));
                    units = 0;
                }
            }
        }
        current.push(ch);
        units += width;
    }
    if !current.is_empty() {
        parts.push(current);
    }
    parts.retain(|part| !part.trim().is_empty());
    parts
}

/// What a messenger offers beyond posting text. Shared code asks before it uses one, so a
/// messenger that lacks it degrades instead of failing.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Capabilities {
    pub edit: bool,
    pub upload: bool,
    pub download: bool,
    pub typing: bool,
}

/// A file that came with an inbound message.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Attachment {
    /// The messenger's id of the file.
    pub id: String,
    pub name: String,
    /// Where it is read from, when the event says; else [`ChannelAdapter::download`] asks by id.
    pub url: Option<String>,
}

/// One inbound message in the form every messenger yields: the fields [`super::intake`] reads
/// (`message`: id, conversation, sender, text), its thread and its files.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Received {
    pub message: Incoming,
    pub thread: Option<String>,
    pub attachments: Vec<Attachment>,
}

/// Why an edit, a file or a typing signal did not go through.
#[derive(Debug, thiserror::Error)]
pub enum DeliveryError {
    /// The same call can never succeed.
    #[error("{0}")]
    Permanent(HubError),
    #[error("{0}")]
    Retryable(HubError),
    #[error("this messenger cannot {0}")]
    Unsupported(&'static str),
}

impl From<HubError> for DeliveryError {
    fn from(error: HubError) -> Self {
        if error.permanent_refusal().is_some() {
            Self::Permanent(error)
        } else {
            Self::Retryable(error)
        }
    }
}

pub type Delivery<T> = std::result::Result<T, DeliveryError>;

/// One chat token of a messenger.
pub struct Secret {
    /// The names it is read by, in order; the first that is set decides.
    pub names: &'static [&'static str],
    /// Its file under the bot's secrets directory.
    pub file: &'static str,
    /// What every valid value starts with; empty for any value.
    pub prefix: &'static str,
}

/// Where the channel of a supervisor conversation comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScopeOwner {
    /// The scope names the chat itself.
    Chat,
    /// The scope names a thread: only its live turn names the channel.
    LiveTurn,
}

/// What a messenger's hub status entry is read from.
pub struct HealthProbe<'a> {
    pub pool: &'a SqlitePool,
    /// The hub's tasks are spawned.
    pub running: bool,
    pub config: &'a HubConfig,
}

/// One messenger as hub status reports it, under its id.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ChannelHealth {
    /// This build carries its transport and it has a token.
    pub configured: bool,
    /// What its entry carries beside `configured`.
    pub state: serde_json::Map<String, Value>,
    /// Each reason the hub is not healthy because of it.
    pub problems: Vec<String>,
    pub warnings: Vec<String>,
}

/// Every messenger's status entry, by id.
pub async fn health_of_all(probe: &HealthProbe<'_>) -> BTreeMap<String, ChannelHealth> {
    let mut all = BTreeMap::new();
    for adapter in adapters() {
        all.insert(adapter.id().to_owned(), adapter.health(probe).await);
    }
    all
}

/// What a messenger needs to connect.
#[derive(Clone)]
pub struct ListenContext {
    pub pool: SqlitePool,
    pub control: Arc<dyn AgentControl>,
    pub config: HubConfig,
    pub profiles: ProfileRouter,
    pub meta_session_id: String,
}

/// A configured messenger's connection. The host runs it under the chat token gate
/// ([`crate::chat_gate::ChatGate::supervise`]).
pub struct Listener {
    /// The tokens it connects with, read again whenever the gate looks.
    pub tokens: Box<dyn Fn() -> Vec<Option<String>> + Send + Sync>,
    /// Connects and receives until it fails or the future is dropped.
    pub run: Box<dyn FnMut() -> Pin<Box<dyn Future<Output = ()> + Send>> + Send>,
    /// Work that runs beside the connection for as long as the generation does; what needs a
    /// token takes the chat token gate itself.
    pub beside: Vec<Pin<Box<dyn Future<Output = ()> + Send>>>,
    /// Withdraws what connecting installed for the process when the generation drops it.
    pub installed: Option<Box<dyn std::any::Any + Send + Sync>>,
}

/// One messenger's transport.
#[async_trait]
pub trait ChannelAdapter: Send + Sync {
    /// The stored supervisor channel of its conversations.
    fn provider(&self) -> ChannelProvider;

    /// The platform name of its sessions and outbox rows.
    fn id(&self) -> &'static str {
        self.provider().as_str()
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities::default()
    }

    /// Its name as the owner reads it: Korean, then English.
    fn label(&self) -> (&'static str, &'static str);

    /// Its chat tokens, which the token gate checks before any use.
    fn secrets(&self) -> &'static [Secret] {
        &[]
    }

    /// Applies its environment settings (`lookup`) over the hub config file's.
    fn apply_env(&self, config: &mut HubConfig, lookup: &dyn Fn(&str) -> Option<String>) {
        let _ = (config, lookup);
    }

    /// The variable that names the owner's user id here.
    fn owner_variable(&self) -> &'static str;

    /// What to tell whoever runs the hub when it is the home platform and has no owner.
    fn owner_hint(&self) -> String {
        format!(
            "set {} to the owner's user id on this platform",
            self.owner_variable()
        )
    }

    /// Whether owner notices can go to a channel of its own rather than the owner's DM.
    fn has_home_channel(&self) -> bool {
        false
    }

    /// The channel the config names for owner notices; `None` is the owner DM.
    fn home_channel(&self, config: &HubConfig) -> Option<String> {
        let _ = config;
        None
    }

    /// Fills the home channel the config leaves unset from what the hub imported.
    async fn settle_home(&self, config: &mut HubConfig, pool: &SqlitePool) -> Result<()> {
        let _ = (config, pool);
        Ok(())
    }

    /// The home channel an import left in the database, for work that runs without a config.
    async fn imported_home(&self, pool: &SqlitePool) -> Result<Option<String>> {
        let _ = pool;
        Ok(None)
    }

    /// The conversation a cron `deliver` target `<id>:rest` names, as chat and thread.
    fn cron_target(&self, rest: &str) -> Option<(String, Option<String>)> {
        let chat = rest.trim().trim_start_matches('#').to_owned();
        (!chat.is_empty()).then_some((chat, None))
    }

    /// Whether a cron target that names no messenger is one of its chats (the legacy payloads).
    fn takes_bare_targets(&self) -> bool {
        false
    }

    /// Whether a cron payload's `home_channel` answers for its name when it has no origin.
    fn takes_payload_home(&self) -> bool {
        false
    }

    /// Whether cron output is queued in the outbox, which holds its receipt and retries it,
    /// rather than posted at once.
    fn delivers_through_outbox(&self) -> bool {
        false
    }

    /// The owner's user id on this messenger, when the hub config names one.
    fn configured_owner<'a>(&self, config: &'a HubConfig) -> Option<&'a str> {
        let _ = config;
        None
    }

    /// Its entry in hub status.
    async fn health(&self, probe: &HealthProbe<'_>) -> ChannelHealth {
        let _ = probe;
        ChannelHealth::default()
    }

    /// Its connection for one hub generation; `None` when it is not configured.
    async fn connect(&self, context: &ListenContext) -> Option<Listener> {
        let _ = context;
        None
    }

    /// The messages in one raw transport event; empty for anything else.
    fn receive(&self, event: &Value) -> Vec<Received> {
        let _ = event;
        Vec::new()
    }

    /// Posts one cron or lane delivery. `false` when nothing was sent: a standby, no token, or a
    /// build without the transport.
    async fn deliver(&self, chat: &str, thread: Option<&str>, text: &str) -> Result<bool> {
        let _ = (chat, thread, text);
        Ok(false)
    }

    /// Posts one of the hub's own short lines; it counts like any post.
    async fn post_line(&self, chat: &str, thread: Option<&str>, text: &str) -> Result<bool> {
        self.deliver(chat, thread, text).await
    }

    /// Replaces the text of a posted message. `false` when nothing was sent.
    async fn edit(&self, chat: &str, message_id: &str, text: &str) -> Delivery<bool> {
        let _ = (chat, message_id, text);
        Err(DeliveryError::Unsupported("edit a message"))
    }

    /// Posts a file into a conversation. `false` when nothing was sent.
    async fn upload(
        &self,
        chat: &str,
        thread: Option<&str>,
        name: &str,
        bytes: Vec<u8>,
    ) -> Delivery<bool> {
        let _ = (chat, thread, name, bytes);
        Err(DeliveryError::Unsupported("send a file"))
    }

    /// The bytes of a received file.
    async fn download(&self, attachment: &Attachment) -> Delivery<Vec<u8>> {
        let _ = attachment;
        Err(DeliveryError::Unsupported("read a file"))
    }

    /// Shows that the bot is writing. `false` when nothing was sent.
    async fn typing(&self, chat: &str) -> Delivery<bool> {
        let _ = chat;
        Err(DeliveryError::Unsupported("show typing"))
    }

    /// The session of a conversation a supervisor binding names, so a report lands in the same
    /// lane as the inbound message it answers. `owner_id` is the owner's user id here.
    fn bound_session(&self, channel: &str, thread: Option<String>, owner_id: &str) -> SessionKey {
        SessionKey::new(self.id(), None::<String>, channel, thread, owner_id)
    }

    /// How a supervisor conversation scope of this messenger names its channel; `None` for a
    /// scope that is not its own.
    fn scope_owner(&self, scope: &ConversationScope) -> Option<ScopeOwner> {
        let _ = scope;
        None
    }

    /// Whether `chat` is a direct message whose messages can have threads below them.
    fn is_direct(&self, chat: &str) -> bool {
        let _ = chat;
        false
    }

    /// Whether `chat` is proven to be a conversation of one person with the bot (a private chat or
    /// direct message), so nobody else reads what is posted there. Unknown is `false`.
    fn is_private(&self, chat: &str) -> bool {
        let _ = chat;
        false
    }

    /// Whether `chat` is proven to be read by more than one person (a channel or a group), so an
    /// approval card is never posted there. Unknown is `false`.
    fn is_shared(&self, chat: &str) -> bool {
        let _ = chat;
        false
    }

    /// Whether [`Self::resume`] can run now; until then a stored request waits without using up an
    /// attempt.
    fn can_resume(&self) -> bool {
        true
    }

    /// Whether a dashboard session of this messenger is also read in its thread there.
    fn shows_dashboard_sessions(&self) -> bool {
        false
    }

    /// Runs again an owner turn that failed or was cut off, from the `data` it stored as
    /// [`crate::supervisor::obligations::Resume::Messenger`].
    async fn resume(&self, pool: &SqlitePool, control: Arc<dyn AgentControl>, data: Value) {
        let _ = (pool, control, data);
    }

    /// Whether the owner's private chat here is the lead itself, with nothing to look up.
    fn leads_with_owner_chat(&self) -> bool {
        false
    }

    /// The owner's DM session as the lead, opened when needed; `None` keeps the configured one.
    async fn owner_lead(&self, pool: &SqlitePool, owner: &str) -> Option<String> {
        let _ = (pool, owner);
        None
    }

    /// The home channel session a report about `lead`, a session of this messenger, is also
    /// sent to.
    async fn report_target(&self, pool: &SqlitePool, lead: &SessionKey) -> Option<SessionKey> {
        let _ = (pool, lead);
        None
    }

    /// The messages of the thread rooted at `thread`, as `(id, text)`; empty when the
    /// messenger cannot read one back.
    async fn thread_messages(&self, chat: &str, thread: &str) -> Result<Vec<(String, String)>> {
        let _ = (chat, thread);
        Ok(Vec::new())
    }

    /// Whether its own posting already attaches a reply's rendered tables as images.
    fn attaches_tables(&self) -> bool {
        false
    }

    /// The session the hub's own lines about a request from this conversation are queued under.
    fn notice_session(&self, channel: &str, thread: Option<String>) -> SessionKey {
        self.bound_session(channel, thread, "owner")
    }

    /// Whether owner text arriving here may teach memory.
    fn owner_words_teach(&self) -> bool {
        true
    }

    /// Whether this build carries the messenger's transport.
    fn available(&self) -> bool;

    fn abilities(&self) -> Abilities;

    /// Whether `message` was written by the owner, whose id on this messenger is `owner_id`.
    fn is_owner(&self, message: &Incoming, owner_id: &str) -> bool {
        !message.sender_is_bot && !owner_id.is_empty() && message.sender == owner_id
    }

    /// The parts an outbox text posts as. A `card` carries its own layout and stays whole.
    fn split(&self, text: &str, card: bool) -> Vec<String> {
        let _ = card;
        let abilities = self.abilities();
        split_text(text, abilities.max_text, abilities.unit)
    }

    /// Whether a reply is first posted through the claimed, part-by-part outbox path, so a
    /// failed part is retried without repeating the ones before it.
    fn posts_in_parts(&self) -> bool {
        true
    }

    /// Posts `text` into the session and names the first message it landed as. `None` when
    /// nothing was sent: no token, a standby, or a build without the transport.
    async fn send(&self, session: &SessionKey, text: &str) -> Result<Option<PostedMessage>>;

    /// Posts one outbox part with its stored buttons, saying whether a retry is safe.
    async fn send_part(
        &self,
        session: &SessionKey,
        part: &str,
        buttons: Option<Value>,
    ) -> SlackSend;

    /// Posts `text` where the owner wrote `message_id`.
    async fn reply(&self, channel: &str, message_id: &str, text: &str) -> Result<()>;

    /// The answer buttons of `card`, in the form [`ChannelAdapter::send_part`] takes them.
    fn buttons(&self, text: &str, card: &ApprovalCard) -> Option<Value> {
        let _ = (text, card);
        None
    }

    /// Remembers what a click on [`ChannelAdapter::buttons`] needs.
    async fn remember_buttons(
        &self,
        conn: &mut sqlx::SqliteConnection,
        card: &ApprovalCard,
    ) -> Result<()> {
        let _ = (conn, card);
        Ok(())
    }

    /// The notice text of `card`: where there are no buttons its options are numbered.
    fn notice_text(&self, text: &str, card: &ApprovalCard) -> String {
        if self.abilities().buttons || card.options.is_empty() {
            return text.to_owned();
        }
        let options: Vec<String> = card
            .options
            .iter()
            .enumerate()
            .map(|(index, option)| format!("{}. {option}", index + 1))
            .collect();
        format!("{text}\n\n{}", options.join("\n"))
    }

    /// What follows outbox row `id` once every part of it is posted. Best effort: the text is
    /// delivered, so a failure is only logged.
    async fn delivered(
        &self,
        pool: &SqlitePool,
        id: i64,
        session: &SessionKey,
        posted: &PostedMessage,
        plain: bool,
    ) {
        let _ = (pool, id, session, posted, plain);
    }
}

static ADAPTERS: OnceLock<&'static [&'static dyn ChannelAdapter]> = OnceLock::new();

/// Installs the messengers of this process; the first call wins. The composition root
/// (`ferryx_hub_engine::install`) calls it before anything reads a hub setting. The first entry
/// is the home platform of a hub that names none.
pub fn register(adapters: &'static [&'static dyn ChannelAdapter]) {
    let _ = ADAPTERS.set(adapters);
}

/// Every messenger with an implementation. Tests of the crates below the adapters see stand-ins.
///
/// # Panics
/// When no composition root registered them: a process that reads hub settings without
/// `ferryx_hub_engine::install` would otherwise silently have no messenger.
pub fn adapters() -> &'static [&'static dyn ChannelAdapter] {
    let registered = ADAPTERS.get().copied();
    #[cfg(any(test, feature = "test-support"))]
    let registered = registered.or(Some(super::test_messengers::MESSENGERS));
    registered.expect("ferryx_hub_engine::install registers the messenger adapters first")
}

/// The adapter of the messenger named `platform`.
pub fn adapter_for(platform: &str) -> Option<&'static dyn ChannelAdapter> {
    adapters()
        .iter()
        .copied()
        .find(|adapter| platform.eq_ignore_ascii_case(adapter.id()))
}

/// The home platform of a hub whose settings name none.
pub fn default_home() -> &'static dyn ChannelAdapter {
    adapters()[0]
}

/// The first home channel an import left, with the messenger it belongs to.
pub async fn imported_home(
    pool: &SqlitePool,
) -> Result<Option<(&'static dyn ChannelAdapter, String)>> {
    for &adapter in adapters() {
        if let Some(channel) = adapter.imported_home(pool).await? {
            return Ok(Some((adapter, channel)));
        }
    }
    Ok(None)
}

/// The messengers this build can use.
pub fn available() -> impl Iterator<Item = &'static dyn ChannelAdapter> {
    adapters()
        .iter()
        .copied()
        .filter(|adapter| adapter.available())
}

/// Where a posted message landed: the channel the platform reports and the message id
/// (Slack `ts`) when it returned one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PostedMessage {
    pub channel: String,
    pub ts: Option<String>,
}

/// One inbound message, normalized by its messenger.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Incoming {
    pub chat: String,
    pub message_id: String,
    pub sender: String,
    pub sender_is_bot: bool,
    /// A one-to-one chat with the bot.
    pub private: bool,
    pub text: String,
    /// The message this one replies to.
    pub reply_to: Option<String>,
    /// Who wrote it, when the sender forwarded it.
    pub forwarded_from: Option<String>,
}

/// The outcome of one outbox post to Slack, as far as a retry is concerned.
#[derive(Debug)]
pub enum SlackSend {
    /// Nothing was sent: there is no bot token, this hub is a standby, or the rate cap holds it.
    NotSent,
    Posted(PostedMessage),
    /// Slack certainly did not post it; a retry may send it.
    Rejected(HubError),
    /// Slack may have posted it; a retry could duplicate it.
    Uncertain(HubError),
}
