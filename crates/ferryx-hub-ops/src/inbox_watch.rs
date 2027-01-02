//! Inbox watchers. The same events omo raises: startup, `imsg watch`, new mail from the daemon's mail backend,
//! a Kakao timer (first tick at 120s, then every 120s), and a GitHub tick every 300s.
//! Each event collects only its source, advances that source's cursor, then classifies,
//! writes a digest, and opens proposals for bot items.
pub use crate::tool_output::{decode_structured_output, is_auth_failure, run_json};
use std::time::Duration;

use chrono::{DateTime, Utc};
use serde_json::Value;
use sqlx::SqlitePool;

use crate::error::{HubError, Result};
use crate::inbox::classify_pending;
use crate::inbox_sources::{commit_source_items, parse_imessage, parse_kakao_messages, SourceItem};
use crate::judge::Judge;
use crate::storage::now_rfc3339;

pub const KAKAO_FIRST: Duration = Duration::from_secs(120);
pub const KAKAO_EVERY: Duration = Duration::from_secs(120);
pub const GITHUB_EVERY: Duration = Duration::from_secs(300);

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InboxWatcherEvent {
    Startup,
    GatewayMessage,
    IMessage { rowid: Option<i64> },
    Mail,
    Periodic,
    Github,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SourceKind {
    Mail,
    Kakao,
    Discord,
    Imessage,
    Slack,
    Github,
}

impl SourceKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Mail => "mail",
            Self::Kakao => "kakao",
            Self::Discord => "discord",
            Self::Imessage => "imessage",
            Self::Slack => "slack",
            Self::Github => "github",
        }
    }
}

pub fn filter_sources(event: &InboxWatcherEvent) -> &'static [SourceKind] {
    match event {
        InboxWatcherEvent::Startup => &[
            SourceKind::Mail,
            SourceKind::Kakao,
            SourceKind::Imessage,
            SourceKind::Github,
            SourceKind::Discord,
            SourceKind::Slack,
        ],
        InboxWatcherEvent::GatewayMessage => &[SourceKind::Discord, SourceKind::Slack],
        InboxWatcherEvent::IMessage { .. } => &[SourceKind::Imessage],
        InboxWatcherEvent::Mail => &[SourceKind::Mail],
        InboxWatcherEvent::Periodic => &[SourceKind::Kakao],
        InboxWatcherEvent::Github => &[SourceKind::Github],
    }
}

pub fn imsg_watch_args(since_rowid: Option<i64>) -> Vec<String> {
    let mut args = vec!["watch".into(), "--json".into()];
    if let Some(rowid) = since_rowid {
        args.push("--since-rowid".into());
        args.push(rowid.to_string());
    }
    args
}

pub fn imsg_chats_args() -> Vec<String> {
    vec![
        "chats".into(),
        "--limit".into(),
        "50".into(),
        "--json".into(),
    ]
}

pub fn parse_imsg_watch_line(line: &str) -> Option<i64> {
    let parsed: Value = serde_json::from_str(line).ok()?;
    parsed
        .get("id")
        .or_else(|| parsed.get("rowid"))
        .and_then(|value| {
            value
                .as_i64()
                .or_else(|| value.as_str().and_then(|text| text.parse().ok()))
        })
}

pub fn github_enabled_from(raw: Option<&str>) -> bool {
    matches!(
        raw.map(|value| value.trim().to_ascii_lowercase())
            .as_deref(),
        Some("1" | "true" | "yes" | "on")
    )
}

pub async fn latest_imessage_rowid(pool: &SqlitePool) -> Result<Option<i64>> {
    let refs: Vec<String> = sqlx::query_scalar(
        "SELECT source_ref FROM inbox_items WHERE source = 'imessage' AND source_ref GLOB '[0-9]*'",
    )
    .fetch_all(pool)
    .await?;
    Ok(refs
        .iter()
        .filter_map(|value| value.parse::<i64>().ok())
        .max())
}

pub async fn cursor_of(pool: &SqlitePool, source: &str) -> Result<Option<String>> {
    Ok(
        sqlx::query_scalar("SELECT cursor FROM inbox_cursors WHERE source = ?")
            .bind(source)
            .fetch_optional(pool)
            .await?,
    )
}

async fn store_cursor(pool: &SqlitePool, source: &str, cursor: &str) -> Result<()> {
    sqlx::query(
        "INSERT INTO inbox_cursors(source, cursor, updated_at) VALUES(?,?,?)
         ON CONFLICT(source) DO UPDATE SET cursor = excluded.cursor, updated_at = excluded.updated_at
         WHERE inbox_cursors.cursor IS NOT excluded.cursor",
    )
    .bind(source)
    .bind(cursor)
    .bind(now_rfc3339())
    .execute(pool)
    .await?;
    Ok(())
}

/// Parses one source payload with that source's cursor, commits new rows, and
/// classifies anything that still has no decision.
/// Commits one batch (omo's prefilter runs in the commit) and triages what is new. Returns the
/// number of rows stored or refreshed.
///
/// Like omo-gateway there is no per-batch digest (the daily digest cron writes one) and no
/// generic "handle inbox item" proposal: a bot item without a concrete action goes to the action
/// loop, which hands it to the lead.
pub async fn ingest_parsed(
    pool: &SqlitePool,
    source: SourceKind,
    items: Vec<SourceItem>,
    cursor: &str,
    judge: &Judge,
    now: DateTime<Utc>,
) -> Result<u64> {
    let fetched = items.len();
    let kept = commit_source_items(pool, &items).await?;
    if !cursor.is_empty() {
        store_cursor(pool, source.as_str(), cursor).await?;
    }
    if fetched > 0 {
        tracing::info!(
            source = source.as_str(),
            fetched,
            kept,
            "inbox items collected"
        );
    }
    let lead = crate::lanes::lead::default_lead_or("meta");
    classify_pending(
        pool,
        judge,
        now,
        &lead,
        |_id, _class| async move { Ok(None) },
    )
    .await?;
    Ok(kept)
}

pub fn imessage_items(
    chats: &Value,
    histories: &[(String, Value)],
    cursor: Option<&str>,
) -> Result<(Vec<SourceItem>, String)> {
    parse_imessage(chats, histories, cursor)
}

pub fn kakao_items(
    room_id: &str,
    room_title: Option<&str>,
    room_type: &str,
    page: &Value,
    floor: &str,
) -> Result<(Vec<SourceItem>, Option<String>, Option<String>)> {
    parse_kakao_messages(room_id, room_title, room_type, page, floor)
}

/// Drains watcher events until the channel closes. Timers and child processes
/// send on `events`; this task is what the daemon aborts on `ferryx hub stop`.
pub async fn serve<F, Fut>(
    pool: SqlitePool,
    mut events: tokio::sync::mpsc::Receiver<InboxWatcherEvent>,
    judge: Judge,
    mut fetch: F,
) -> Result<()>
where
    F: FnMut(SourceKind, Option<String>) -> Fut + Send,
    Fut: std::future::Future<Output = Result<Option<(Vec<SourceItem>, String)>>> + Send,
{
    serve_coalesced(pool, &mut events, judge, &mut fetch, MAIL_MIN_GAP).await
}

/// Shortest gap between two mail collections. One sync can land several new messages within a
/// minute, each raising an arrival; they collapse into one fetch.
pub const MAIL_MIN_GAP: Duration = Duration::from_secs(30);

async fn serve_coalesced<F, Fut>(
    pool: SqlitePool,
    events: &mut tokio::sync::mpsc::Receiver<InboxWatcherEvent>,
    judge: Judge,
    fetch: &mut F,
    mail_gap: Duration,
) -> Result<()>
where
    F: FnMut(SourceKind, Option<String>) -> Fut + Send,
    Fut: std::future::Future<Output = Result<Option<(Vec<SourceItem>, String)>>> + Send,
{
    let mut last_mail: Option<tokio::time::Instant> = None;
    let mut mail_deferred = false;
    loop {
        let due = last_mail.map(|at| at + mail_gap);
        let mut sources: Vec<SourceKind> = Vec::new();
        tokio::select! {
            event = events.recv() => match event {
                Some(event) => sources.extend_from_slice(filter_sources(&event)),
                None => break,
            },
            _ = tokio::time::sleep_until(due.unwrap_or_else(tokio::time::Instant::now)), if mail_deferred => {
                sources.push(SourceKind::Mail);
            }
        }
        // Everything already queued joins this pass instead of starting its own.
        while let Ok(event) = events.try_recv() {
            sources.extend_from_slice(filter_sources(&event));
        }
        let mut unique: Vec<SourceKind> = Vec::new();
        for source in sources {
            if !unique.contains(&source) {
                unique.push(source);
            }
        }
        let now = Utc::now();
        for source in &unique {
            if *source == SourceKind::Mail {
                if last_mail.is_some_and(|at| at.elapsed() < mail_gap) {
                    mail_deferred = true;
                    continue;
                }
                mail_deferred = false;
                last_mail = Some(tokio::time::Instant::now());
            }
            let cursor = cursor_of(&pool, source.as_str()).await?;
            match fetch(*source, cursor).await {
                Ok(Some((items, next))) => {
                    // Items are committed before triage. A judge timeout or a missing judge
                    // leaves them pending for the next pass; it must not end the inbox loop.
                    if let Err(error) =
                        ingest_parsed(&pool, *source, items, &next, &judge, now).await
                    {
                        tracing::warn!(source = source.as_str(), %error, "inbox items stored but not triaged");
                    }
                }
                Ok(None) => {}
                Err(error) => {
                    tracing::warn!(source = source.as_str(), %error, "inbox source collection failed");
                }
            }
        }
    }
    Ok(())
}

pub fn watcher_channel() -> (
    tokio::sync::mpsc::Sender<InboxWatcherEvent>,
    tokio::sync::mpsc::Receiver<InboxWatcherEvent>,
) {
    tokio::sync::mpsc::channel(64)
}

pub fn on_gateway_message(sender: &tokio::sync::mpsc::Sender<InboxWatcherEvent>) -> bool {
    match sender.try_send(InboxWatcherEvent::GatewayMessage) {
        Ok(()) | Err(tokio::sync::mpsc::error::TrySendError::Full(_)) => true,
        Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => false,
    }
}

/// Kakao's first collection is 120s after start, then every 120s. GitHub is every 300s.
/// Both skip a missed tick instead of bursting.
pub async fn run_source_timers(
    sender: tokio::sync::mpsc::Sender<InboxWatcherEvent>,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
) {
    let mut kakao =
        tokio::time::interval_at(tokio::time::Instant::now() + KAKAO_FIRST, KAKAO_EVERY);
    kakao.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut github =
        tokio::time::interval_at(tokio::time::Instant::now() + GITHUB_EVERY, GITHUB_EVERY);
    github.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        if *shutdown.borrow() {
            break;
        }
        tokio::select! {
            _ = kakao.tick() => {
                if sender.send(InboxWatcherEvent::Periodic).await.is_err() {
                    break;
                }
            }
            _ = github.tick() => {
                if sender.send(InboxWatcherEvent::Github).await.is_err() {
                    break;
                }
            }
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() {
                    break;
                }
            }
        }
    }
}

pub fn imsg_command(since_rowid: Option<i64>) -> (&'static str, Vec<String>) {
    ("imsg", imsg_watch_args(since_rowid))
}

pub fn imsg_history_args(chat_id: &str) -> Vec<String> {
    vec![
        "history".into(),
        "--chat-id".into(),
        chat_id.into(),
        "--limit".into(),
        "50".into(),
        "--json".into(),
    ]
}

pub const BACKOFF_INITIAL: Duration = Duration::from_secs(5);
pub const BACKOFF_MAX: Duration = Duration::from_secs(300);
pub const HEALTHY_RUN: Duration = Duration::from_secs(60);
pub const STDERR_TAIL_MAX: usize = 2048;
const GITHUB_PR_QUERY: &str = "query{search(query:\"is:pr author:@me archived:false sort:updated-desc\",type:ISSUE,first:50){nodes{... on PullRequest{url title number updatedAt state repository{nameWithOwner} commits(last:1){nodes{commit{oid statusCheckRollup{state}}}}}}}}";

/// The running collectors' event sender for gateway wakes. Every [`spawn`] replaces it, so a
/// later hub generation in the same process (a stand-down then re-promotion, a hub stop then
/// start) gets the wakes; the generation that set it clears it when its collectors end.
static GATEWAY_EVENTS: std::sync::RwLock<Option<tokio::sync::mpsc::Sender<InboxWatcherEvent>>> =
    std::sync::RwLock::new(None);

/// Clears [`GATEWAY_EVENTS`] on drop, unless a later generation already replaced it.
struct GatewayRegistration(tokio::sync::mpsc::Sender<InboxWatcherEvent>);

impl GatewayRegistration {
    fn install(sender: tokio::sync::mpsc::Sender<InboxWatcherEvent>) -> Self {
        *GATEWAY_EVENTS
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(sender.clone());
        Self(sender)
    }
}

impl Drop for GatewayRegistration {
    fn drop(&mut self) {
        let mut slot = GATEWAY_EVENTS
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if slot
            .as_ref()
            .is_some_and(|current| current.same_channel(&self.0))
        {
            *slot = None;
        }
    }
}

pub fn inbox_enabled() -> bool {
    crate::hub_env::var("OMON_INBOX_ENABLED")
        .map(|value| !matches!(value.to_lowercase().as_str(), "0" | "false" | "no"))
        .unwrap_or(true)
}

pub fn notify_gateway() {
    let sender = GATEWAY_EVENTS
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    if let Some(sender) = sender {
        let _ = sender.try_send(InboxWatcherEvent::GatewayMessage);
    }
}

/// Records one chat message for the inbox. The owner's own messages are skipped: they are
/// requests to the bot, not contacts for the owner (omo's Slack source drops `author_id = owner`
/// for the same reason), and recording them sent the owner his own words back as
/// "📬 [슬랙] 알 수 없음 — …" alerts. Author and channel are kept so an alert can name who wrote.
pub async fn note_gateway(
    pool: &SqlitePool,
    inbound: &crate::chat::router::Inbound,
    owner_id: &str,
) -> Result<()> {
    if inbound.user_id.is_empty() || inbound.user_id == owner_id {
        return Ok(());
    }
    let id = inbound
        .event_id
        .clone()
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    let metadata = serde_json::json!({
        "author": inbound.user_id,
        "channel": inbound.channel_id,
        "thread": inbound.thread_id,
    });
    sqlx::query(
        "INSERT OR IGNORE INTO messages(id, session_key, role, content, metadata_json, created_at) VALUES(?,?, 'user', ?, ?, ?)",
    )
    .bind(&id)
    .bind(format!("{}:gateway", inbound.platform))
    .bind(&inbound.text)
    .bind(metadata.to_string())
    .bind(now_rfc3339())
    .execute(pool)
    .await?;
    notify_gateway();
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WatcherRun {
    Completed,
    Failed,
    AuthFailed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Backoff {
    pub delay: Duration,
    pub auth_failures: u32,
}

impl Default for Backoff {
    fn default() -> Self {
        Self {
            delay: BACKOFF_INITIAL,
            auth_failures: 0,
        }
    }
}

impl Backoff {
    pub fn step(&mut self, run: WatcherRun, ran_for: Duration) -> Duration {
        match run {
            WatcherRun::Completed => {
                self.auth_failures = 0;
                self.delay = BACKOFF_INITIAL;
                self.delay
            }
            WatcherRun::Failed => {
                self.auth_failures = 0;
                if ran_for >= HEALTHY_RUN {
                    self.delay = BACKOFF_INITIAL;
                }
                let wait = self.delay;
                self.delay = (self.delay * 2).min(BACKOFF_MAX);
                wait
            }
            WatcherRun::AuthFailed => {
                self.auth_failures = self.auth_failures.saturating_add(1);
                let wait = self.delay;
                self.delay = (self.delay * 2).min(BACKOFF_MAX);
                wait
            }
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WatcherExit {
    Stop,
    Failed { stderr_tail: String },
    Completed,
}

pub async fn fetch_imessage_with(
    program: &str,
    cursor: Option<&str>,
) -> Result<(Vec<SourceItem>, String)> {
    let chats = run_json(program, &imsg_chats_args()).await?;
    let since = cursor
        .and_then(|value| DateTime::parse_from_rfc3339(value).ok())
        .map(|value| value.with_timezone(&Utc));
    let rows = match &chats {
        Value::Array(values) => values.clone(),
        Value::Null => Vec::new(),
        other => vec![other.clone()],
    };
    let mut kept = Vec::new();
    let mut histories = Vec::new();
    for chat in rows {
        let id = match chat.get("id") {
            Some(Value::String(text)) if !text.is_empty() => text.clone(),
            Some(Value::Number(number)) => number.to_string(),
            _ => continue,
        };
        let at = chat
            .get("last_message_at")
            .and_then(Value::as_str)
            .unwrap_or("");
        let chat_time = DateTime::parse_from_rfc3339(at)
            .ok()
            .map(|value| value.with_timezone(&Utc));
        if since.is_some_and(|cursor| chat_time.is_some_and(|at| at <= cursor)) {
            continue;
        }
        histories.push((
            id.clone(),
            run_json(program, &imsg_history_args(&id)).await?,
        ));
        kept.push(chat);
    }
    if kept.is_empty() {
        return Ok((Vec::new(), cursor.unwrap_or("").to_owned()));
    }
    imessage_items(&Value::Array(kept), &histories, cursor)
}

/// New inbox mail of every account since `cursor`, from the daemon's mail backend.
pub async fn fetch_mail_from(
    source: &dyn crate::inbox_mail::MailSource,
    cursor: Option<&str>,
) -> Result<(Vec<SourceItem>, String)> {
    let messages = source
        .inbox_since(
            crate::inbox_mail::mail_cursor(cursor),
            crate::inbox_mail::BATCH,
        )
        .await?;
    Ok(crate::inbox_mail::items_from(&messages, cursor))
}

/// Drops collected items of accounts the owner now keeps from the assistant. A failure to
/// read the setting is logged and retried on the next collection.
async fn purge_excluded_mail(pool: &SqlitePool, source: &dyn crate::inbox_mail::MailSource) {
    match source.excluded_accounts().await {
        Ok(excluded) if !excluded.is_empty() => {
            match crate::inbox_mail::purge_accounts(pool, &excluded).await {
                Ok(0) => {}
                Ok(removed) => tracing::info!(
                    removed,
                    "purged inbox mail of accounts kept from the assistant"
                ),
                Err(error) => tracing::warn!(%error, "could not purge excluded mail accounts"),
            }
        }
        Ok(_) => {}
        Err(error) => tracing::warn!(%error, "could not read the accounts kept from the assistant"),
    }
}

pub async fn fetch_github_with(
    program: &str,
    cursor: Option<&str>,
) -> Result<(Vec<SourceItem>, String)> {
    let notifications = run_json(
        program,
        &[
            "api".into(),
            "notifications?participating=true&per_page=50".into(),
        ],
    )
    .await?;
    let query = format!("query={GITHUB_PR_QUERY}");
    let prs = run_json(
        program,
        &["api".into(), "graphql".into(), "-f".into(), query],
    )
    .await?;
    let poll = crate::inbox_sources::github_diff(cursor, &notifications, &prs)?;
    Ok((poll.items, poll.cursor))
}

pub async fn fetch_kind(
    pool: &SqlitePool,
    kind: SourceKind,
    cursor: Option<&str>,
) -> Result<Option<(Vec<SourceItem>, String)>> {
    match kind {
        SourceKind::Imessage => {
            #[cfg(target_os = "macos")]
            {
                fetch_imessage_with("imsg", cursor).await.map(Some)
            }
            #[cfg(not(target_os = "macos"))]
            {
                let _ = cursor;
                Ok(None)
            }
        }
        SourceKind::Mail => {
            let Some(source) = crate::inbox_mail::installed() else {
                return Ok(None);
            };
            purge_excluded_mail(pool, source).await;
            fetch_mail_from(source, cursor).await.map(Some)
        }
        SourceKind::Kakao => fetch_kakao(pool, cursor).await,
        SourceKind::Github => {
            if !github_enabled_from(
                crate::hub_env::var("OMON_GITHUB_SOURCE_ENABLED")
                    .ok()
                    .as_deref(),
            ) {
                return Ok(None);
            }
            fetch_github_with("gh", cursor).await.map(Some)
        }
        SourceKind::Discord | SourceKind::Slack => fetch_gateway(pool, kind, cursor).await,
    }
}

async fn fetch_gateway(
    pool: &SqlitePool,
    kind: SourceKind,
    cursor: Option<&str>,
) -> Result<Option<(Vec<SourceItem>, String)>> {
    let rows: Vec<(String, String, String, String)> = sqlx::query_as(
        "SELECT id, content, metadata_json, created_at FROM messages
         WHERE session_key = ? AND (? IS NULL OR created_at > ?)
         ORDER BY created_at",
    )
    .bind(format!("{}:gateway", kind.as_str()))
    .bind(cursor)
    .bind(cursor)
    .fetch_all(pool)
    .await?;
    if rows.is_empty() {
        return Ok(None);
    }
    let mut newest = cursor.unwrap_or("").to_owned();
    let mut items = Vec::new();
    for (id, content, metadata, created_at) in rows {
        let received = DateTime::parse_from_rfc3339(&created_at)
            .map(|value| value.with_timezone(&Utc))
            .unwrap_or_else(|_| Utc::now());
        if created_at > newest {
            newest = created_at;
        }
        let metadata: serde_json::Value = serde_json::from_str(&metadata).unwrap_or_default();
        let field = |key: &str| {
            metadata
                .get(key)
                .and_then(serde_json::Value::as_str)
                .filter(|value| !value.is_empty())
                .map(str::to_owned)
        };
        items.push(SourceItem {
            source: kind.as_str(),
            source_ref: id,
            snippet: content,
            received_at: received,
            thread_ref: field("thread"),
            author: field("author"),
            title: None,
            link: None,
            room_type: None,
            mail_categories: Vec::new(),
        });
    }
    Ok(Some((items, newest)))
}

/// The PirateTalk (KakaoTalk bridge) base URL from `OMON_PIRATETALK_URL`. There is no default:
/// unset or blank, the KakaoTalk source is off.
pub fn piratetalk_url_from(raw: Option<&str>) -> Option<String> {
    raw.map(|value| value.trim().trim_end_matches('/').to_owned())
        .filter(|value| !value.is_empty())
}

/// One collection pass of the KakaoTalk source; `None` when `OMON_PIRATETALK_URL` is not set
/// (logged once per process).
pub async fn fetch_kakao(
    pool: &SqlitePool,
    cursor: Option<&str>,
) -> Result<Option<(Vec<SourceItem>, String)>> {
    let Some(base) =
        piratetalk_url_from(crate::hub_env::var("OMON_PIRATETALK_URL").ok().as_deref())
    else {
        static LOGGED: std::sync::Once = std::sync::Once::new();
        LOGGED.call_once(|| {
            tracing::info!("OMON_PIRATETALK_URL is not set; the KakaoTalk inbox source is off");
        });
        return Ok(None);
    };
    let rooms = crate::hub_env::var("OMON_INBOX_KAKAO_ROOMS").ok();
    fetch_kakao_at(pool, &base, rooms.as_deref(), cursor)
        .await
        .map(Some)
}

/// Records each room's read state as PirateTalk reports it, so an owner alert can tell at send
/// time whether he already read the message in KakaoTalk. A row changes only when the room's
/// state did, so an idle poll writes nothing.
#[cfg(any(feature = "hub-slack", feature = "hub-discord", feature = "hub-voice"))]
async fn store_kakao_room_reads(pool: &SqlitePool, rooms: &[(&str, &Value)]) -> Result<()> {
    use crate::storage::WriteTx;
    let mut tx = pool.begin_write().await?;
    let stamp = crate::storage::now_rfc3339();
    for (id, room) in rooms {
        let last_read = match room.get("lastReadLogId") {
            Some(Value::String(text)) if !text.trim().is_empty() => Some(text.trim().to_owned()),
            Some(Value::Number(number)) => Some(number.to_string()),
            _ => None,
        };
        let unread = room.get("unreadCount").and_then(Value::as_i64);
        sqlx::query(
            "INSERT INTO kakao_room_reads(room_id, last_read_log_id, unread_count, updated_at)
             VALUES(?, ?, ?, ?)
             ON CONFLICT(room_id) DO UPDATE SET last_read_log_id = excluded.last_read_log_id,
                 unread_count = excluded.unread_count, updated_at = excluded.updated_at
             WHERE kakao_room_reads.last_read_log_id IS NOT excluded.last_read_log_id
                OR kakao_room_reads.unread_count IS NOT excluded.unread_count",
        )
        .bind(id)
        .bind(last_read)
        .bind(unread)
        .bind(&stamp)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(())
}

#[cfg(any(feature = "hub-slack", feature = "hub-discord", feature = "hub-voice"))]
const KAKAO_FETCH_CONCURRENCY: usize = 16;
#[cfg(any(feature = "hub-slack", feature = "hub-discord", feature = "hub-voice"))]
const KAKAO_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

#[cfg(any(feature = "hub-slack", feature = "hub-discord", feature = "hub-voice"))]
fn is_loopback_base(base: &str) -> bool {
    url::Url::parse(base)
        .ok()
        .and_then(|u| u.host_str().map(str::to_owned))
        .is_some_and(|host| {
            host.eq_ignore_ascii_case("localhost")
                || host == "127.0.0.1"
                || host == "::1"
                || host == "[::1]"
        })
}

#[cfg(any(feature = "hub-slack", feature = "hub-discord", feature = "hub-voice"))]
fn kakao_http_client(base: &str) -> &'static reqwest::Client {
    if is_loopback_base(base) {
        static LOOPBACK_CLIENT: std::sync::OnceLock<reqwest::Client> = std::sync::OnceLock::new();
        LOOPBACK_CLIENT.get_or_init(|| {
            reqwest::Client::builder()
                .no_proxy()
                .build()
                .unwrap_or_else(|_| reqwest::Client::new())
        })
    } else {
        static DEFAULT_CLIENT: std::sync::OnceLock<reqwest::Client> = std::sync::OnceLock::new();
        DEFAULT_CLIENT.get_or_init(reqwest::Client::new)
    }
}

pub async fn fetch_kakao_at(
    pool: &SqlitePool,
    base: &str,
    rooms: Option<&str>,
    cursor: Option<&str>,
) -> Result<(Vec<SourceItem>, String)> {
    #[cfg(any(feature = "hub-slack", feature = "hub-discord", feature = "hub-voice"))]
    {
        let client = kakao_http_client(base);
        let configured: Option<std::collections::HashSet<String>> = rooms.map(|value| {
            value
                .split(',')
                .map(str::trim)
                .filter(|room| !room.is_empty())
                .map(str::to_owned)
                .collect()
        });
        let rooms_value: Value = client
            .get(format!("{base}/api/rooms"))
            .timeout(KAKAO_REQUEST_TIMEOUT)
            .send()
            .await
            .map_err(|error| HubError::message(format!("PirateTalk rooms: {error}")))?
            .error_for_status()
            .map_err(|error| HubError::message(format!("PirateTalk rooms: {error}")))?
            .json()
            .await
            .map_err(|error| HubError::message(format!("PirateTalk rooms JSON: {error}")))?;
        let rooms: Vec<(&str, &Value)> = rooms_value
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default()
            .iter()
            .filter_map(|room| {
                let id = room.get("chatId").and_then(Value::as_str).unwrap_or("");
                let wanted =
                    !id.is_empty() && configured.as_ref().is_none_or(|set| set.contains(id));
                wanted.then_some((id, room))
            })
            .collect();
        // Without read state an alert is never taken as read, so it still reaches the owner.
        if let Err(error) = store_kakao_room_reads(pool, &rooms).await {
            tracing::warn!(%error, "KakaoTalk room read state was not stored; collecting anyway");
        }
        let mut cursor_map = crate::inbox_sources::parse_kakao_cursor(cursor);
        let sem = std::sync::Arc::new(tokio::sync::Semaphore::new(KAKAO_FETCH_CONCURRENCY));
        let mut join_set = tokio::task::JoinSet::new();
        for (idx, (id, room)) in rooms.into_iter().enumerate() {
            let id = id.to_owned();
            let title = room.get("title").and_then(Value::as_str).map(str::to_owned);
            let room_type = room
                .get("type")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let floor = cursor_map.get(&id).cloned().unwrap_or_default();
            let base = base.to_owned();
            let sem = std::sync::Arc::clone(&sem);
            join_set.spawn(async move {
                let _permit = sem.acquire_owned().await.map_err(|_| {
                    HubError::message("PirateTalk room fetch semaphore closed unexpectedly")
                })?;
                let mut before = String::new();
                let mut newest = floor.clone();
                let mut room_items = Vec::new();
                loop {
                    let url = if before.is_empty() {
                        format!("{base}/api/rooms/{}/messages", path_escape(&id))
                    } else {
                        format!(
                            "{base}/api/rooms/{}/messages?before_id={}",
                            path_escape(&id),
                            path_escape(&before)
                        )
                    };
                    let page: Value = client
                        .get(url)
                        .timeout(KAKAO_REQUEST_TIMEOUT)
                        .send()
                        .await
                        .map_err(|error| {
                            HubError::message(format!("PirateTalk messages: {error}"))
                        })?
                        .error_for_status()
                        .map_err(|error| {
                            HubError::message(format!("PirateTalk messages: {error}"))
                        })?
                        .json()
                        .await
                        .map_err(|error| {
                            HubError::message(format!("PirateTalk messages JSON: {error}"))
                        })?;
                    let (page_items, oldest, top) =
                        kakao_items(&id, title.as_deref(), &room_type, &page, &floor)?;
                    if let Some(top) = top {
                        if top > newest {
                            newest = top;
                        }
                    }
                    room_items.extend(page_items);
                    let Some(oldest) = oldest else { break };
                    if !before.is_empty() && oldest >= before {
                        return Err(HubError::message(
                            "PirateTalk paging cursor did not move backwards",
                        ));
                    }
                    before = oldest;
                }
                Ok::<_, HubError>((idx, id, room_items, newest))
            });
        }
        let mut collected = Vec::new();
        while let Some(joined) = join_set.join_next().await {
            let outcome = joined.map_err(|error| {
                HubError::message(format!("PirateTalk room fetch task failed: {error}"))
            })??;
            collected.push(outcome);
        }
        collected.sort_by_key(|(idx, _, _, _)| *idx);
        let mut items = Vec::new();
        for (_, id, room_items, newest) in collected {
            items.extend(room_items);
            if !newest.is_empty() {
                cursor_map.insert(id, newest);
            }
        }
        let next = serde_json::to_string(&cursor_map).unwrap_or_else(|_| "{}".into());
        Ok((items, next))
    }
    #[cfg(not(any(feature = "hub-slack", feature = "hub-discord", feature = "hub-voice")))]
    {
        let _ = (pool, base, rooms, cursor);
        Err(HubError::message(
            "kakao client needs hub-slack, hub-discord, or hub-voice",
        ))
    }
}

#[cfg(any(feature = "hub-slack", feature = "hub-discord", feature = "hub-voice"))]
fn path_escape(value: &str) -> String {
    let mut out = String::new();
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.') {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// Starts the collectors the daemon aborts on `ferryx hub stop`: startup collect,
/// `imsg watch`, mail arrivals from the installed mail source, and the Kakao and GitHub timers.
///
/// The collectors are children of this future ([`join_owned`]): aborting or dropping it (a
/// hub stop, a lease stand-down) aborts every one of them and drops the shutdown sender.
pub async fn spawn(pool: SqlitePool) -> Result<()> {
    if !inbox_enabled() {
        return Ok(());
    }
    match crate::inbox::reconcile_owner_threads(&pool).await {
        Ok(dismissed) => {
            tracing::info!(dismissed, "inbox kept one open owner item per conversation");
        }
        Err(error) => {
            tracing::warn!(%error, "inbox owner-thread reconciliation failed");
        }
    }
    let judge = Judge::from_config(crate::judge::typesafe_from_env());
    let fetch_pool = pool.clone();
    let imsg_pool = pool.clone();
    run_collectors(
        pool,
        judge,
        move |kind, cursor| {
            let pool = fetch_pool.clone();
            async move { fetch_kind(&pool, kind, cursor.as_deref()).await }
        },
        move |events| {
            let pool = imsg_pool.clone();
            async move { run_imsg_once(&pool, &events).await }
        },
        |events| async move { run_mail_once(&events).await },
    )
    .await;
    Ok(())
}

/// [`spawn`]'s collectors with their sources injected: registers the gateway wake sender,
/// queues the startup collect, and runs serve (through `fetch`), the source timers and the
/// imessage and mail watchers (one `imsg_once` / `mail_once` run per supervised attempt) as
/// children of this future until they all end.
async fn run_collectors<F, Fut, I, IFut, M, MFut>(
    pool: SqlitePool,
    judge: Judge,
    fetch: F,
    imsg_once: I,
    mail_once: M,
) where
    F: FnMut(SourceKind, Option<String>) -> Fut + Send + 'static,
    Fut: std::future::Future<Output = Result<Option<(Vec<SourceItem>, String)>>> + Send + 'static,
    I: Fn(tokio::sync::mpsc::Sender<InboxWatcherEvent>) -> IFut + Send + 'static,
    IFut: std::future::Future<Output = WatcherExit> + Send + 'static,
    M: Fn(tokio::sync::mpsc::Sender<InboxWatcherEvent>) -> MFut + Send + 'static,
    MFut: std::future::Future<Output = WatcherExit> + Send + 'static,
{
    let (events, receiver) = watcher_channel();
    let _registration = GatewayRegistration::install(events.clone());
    let _ = events.try_send(InboxWatcherEvent::Startup);
    let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    let serve_pool = pool.clone();
    let mut children = tokio::task::JoinSet::new();
    children.spawn(crate::running_bot::carry(async move {
        let _ = serve(serve_pool, receiver, judge, fetch).await;
    }));
    let timer_events = events.clone();
    let timer_shutdown = shutdown_rx.clone();
    children.spawn(crate::running_bot::carry(async move {
        run_source_timers(timer_events, timer_shutdown).await
    }));
    let imsg_pool = pool.clone();
    let imsg_events = events.clone();
    let imsg_shutdown = shutdown_rx.clone();
    children.spawn(crate::running_bot::carry(async move {
        supervise_command("imessage", &imsg_pool, imsg_shutdown, move || {
            imsg_once(imsg_events.clone())
        })
        .await;
    }));
    let mail_pool = pool;
    let mail_events = events;
    children.spawn(crate::running_bot::carry(async move {
        supervise_command("mail", &mail_pool, shutdown_rx, move || {
            mail_once(mail_events.clone())
        })
        .await;
    }));
    // Held until every child ended or this future is dropped.
    let _shutdown = shutdown_tx;
    join_owned(children).await;
}

/// Waits for every task in `children`. The set is owned by this future, so aborting or
/// dropping the future drops the set, which aborts every child still running.
pub async fn join_owned(mut children: tokio::task::JoinSet<()>) {
    while let Some(ended) = children.join_next().await {
        if let Err(error) = ended {
            if error.is_panic() {
                tracing::warn!(%error, "an inbox collector panicked");
            }
        }
    }
}

/// How long a watcher process must stay up before its health reads `running`.
pub const WATCHER_RUNNING_AFTER: std::time::Duration = std::time::Duration::from_secs(3);

/// How often a running watcher refreshes its `running` health row.
pub const WATCHER_HEARTBEAT: std::time::Duration = std::time::Duration::from_secs(60);

async fn write_watcher_health(pool: &SqlitePool, source: &str, status: &str, detail: Option<&str>) {
    let _ = sqlx::query(
        "INSERT INTO inbox_watcher_health(source, status, detail, updated_at) VALUES(?,?,?,?)
         ON CONFLICT(source) DO UPDATE SET status = excluded.status, detail = excluded.detail, updated_at = excluded.updated_at",
    )
    .bind(source)
    .bind(status)
    .bind(detail)
    .bind(crate::storage::now_rfc3339())
    .execute(pool)
    .await;
}

async fn supervise_command<F, Fut>(
    source: &str,
    pool: &SqlitePool,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
    mut run_once: F,
) where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = WatcherExit>,
{
    let mut backoff = Backoff::default();
    loop {
        if *shutdown.borrow() {
            return;
        }
        let started = std::time::Instant::now();
        let run = run_once();
        tokio::pin!(run);
        let running_mark = tokio::time::sleep(WATCHER_RUNNING_AFTER);
        tokio::pin!(running_mark);
        let outcome = loop {
            tokio::select! {
                exit = &mut run => break exit,
                // A watcher that stays up past the mark started fine: replace a stale failure.
                // The mark repeats every heartbeat so the row stays current while it runs.
                _ = &mut running_mark => {
                    write_watcher_health(pool, source, "running", None).await;
                    running_mark
                        .as_mut()
                        .reset(tokio::time::Instant::now() + WATCHER_HEARTBEAT);
                }
                changed = shutdown.changed() => {
                    if changed.is_err() || *shutdown.borrow() {
                        return;
                    }
                }
            }
        };
        let (run, tail) = match outcome {
            WatcherExit::Stop => return,
            WatcherExit::Completed => (WatcherRun::Completed, String::new()),
            WatcherExit::Failed { stderr_tail } => {
                let run = if is_auth_failure(&stderr_tail) {
                    WatcherRun::AuthFailed
                } else {
                    WatcherRun::Failed
                };
                (run, stderr_tail)
            }
        };
        let wait = backoff.step(run, started.elapsed());
        let status = match run {
            WatcherRun::Completed => "ok",
            WatcherRun::AuthFailed => "auth_failed",
            WatcherRun::Failed => "failed",
        };
        let detail = if tail.is_empty() {
            None
        } else {
            Some(tail.as_str())
        };
        write_watcher_health(pool, source, status, detail).await;
        if !tail.is_empty() {
            tracing::warn!(%tail, "inbox watcher exited");
        }
        tokio::select! {
            _ = tokio::time::sleep(wait) => {}
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() {
                    return;
                }
            }
        }
    }
}

async fn run_imsg_once(
    pool: &SqlitePool,
    sender: &tokio::sync::mpsc::Sender<InboxWatcherEvent>,
) -> WatcherExit {
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (pool, sender);
        return WatcherExit::Stop;
    }
    #[cfg(target_os = "macos")]
    {
        let since = latest_imessage_rowid(pool).await.ok().flatten();
        let (program, args) = imsg_command(since);
        run_lines(
            program,
            &args,
            |line| {
                parse_imsg_watch_line(line)
                    .map(|rowid| InboxWatcherEvent::IMessage { rowid: Some(rowid) })
            },
            sender,
        )
        .await
    }
}

/// Raises a mail collection for every arrival the mail backend reports.
async fn run_mail_once(sender: &tokio::sync::mpsc::Sender<InboxWatcherEvent>) -> WatcherExit {
    let Some(source) = crate::inbox_mail::installed() else {
        return WatcherExit::Stop;
    };
    loop {
        source.arrival().await;
        if sender.send(InboxWatcherEvent::Mail).await.is_err() {
            return WatcherExit::Stop;
        }
    }
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
async fn run_lines<F>(
    program: &str,
    args: &[String],
    mut classify: F,
    sender: &tokio::sync::mpsc::Sender<InboxWatcherEvent>,
) -> WatcherExit
where
    F: FnMut(&str) -> Option<InboxWatcherEvent>,
{
    let mut child = match crate::child_env::command(program)
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
    {
        Ok(child) => child,
        Err(error) => {
            return WatcherExit::Failed {
                stderr_tail: error.to_string(),
            }
        }
    };
    let stderr = child.stderr.take();
    let stderr_task = crate::running_bot::spawn(async move { tail_text(stderr).await });
    let stdout = child.stdout.take();
    let mut saw_event = false;
    if let Some(stdout) = stdout {
        use tokio::io::AsyncBufReadExt;
        let mut lines = tokio::io::BufReader::new(stdout).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            if let Some(event) = classify(&line) {
                saw_event = true;
                if sender.send(event).await.is_err() {
                    let _ = child.kill().await;
                    return WatcherExit::Stop;
                }
            }
        }
    }
    let status = child.wait().await;
    let stderr_tail = tokio::time::timeout(Duration::from_millis(500), stderr_task)
        .await
        .ok()
        .and_then(|result| result.ok())
        .unwrap_or_default();
    let tail: String = stderr_tail
        .chars()
        .rev()
        .take(STDERR_TAIL_MAX)
        .collect::<String>()
        .chars()
        .rev()
        .collect();
    match status {
        Ok(status) if status.success() || saw_event => WatcherExit::Completed,
        _ => WatcherExit::Failed { stderr_tail: tail },
    }
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
async fn tail_text(stderr: Option<tokio::process::ChildStderr>) -> String {
    let Some(stderr) = stderr else {
        return String::new();
    };
    use tokio::io::AsyncBufReadExt;
    let mut lines = tokio::io::BufReader::new(stderr).lines();
    let mut out = String::new();
    while let Ok(Some(line)) = lines.next_line().await {
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(&line);
        if out.len() > STDERR_TAIL_MAX {
            let extra = out.len() - STDERR_TAIL_MAX;
            let mut end = extra;
            while end < out.len() && !out.is_char_boundary(end) {
                end += 1;
            }
            out.replace_range(..end, "");
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Sends on drop: proves a child task's future was dropped (aborted), not merely idle.
    struct DropSignal(Option<tokio::sync::oneshot::Sender<()>>);

    impl Drop for DropSignal {
        fn drop(&mut self) {
            if let Some(sender) = self.0.take() {
                let _ = sender.send(());
            }
        }
    }

    /// One hub generation's collectors ([`run_collectors`], the wiring [`spawn`] runs) with
    /// fake sources: every fetch is reported on `fetched`; each imessage or mail watcher run
    /// reports its start on `started` and then waits forever, holding a [`DropSignal`].
    fn generation(
        pool: SqlitePool,
        fetched: tokio::sync::mpsc::UnboundedSender<SourceKind>,
        started: tokio::sync::mpsc::UnboundedSender<(
            &'static str,
            tokio::sync::oneshot::Receiver<()>,
        )>,
    ) -> tokio::task::JoinHandle<()> {
        type Started =
            tokio::sync::mpsc::UnboundedSender<(&'static str, tokio::sync::oneshot::Receiver<()>)>;
        let watcher = |name: &'static str, started: Started| {
            move |_events: tokio::sync::mpsc::Sender<InboxWatcherEvent>| {
                let (drop_tx, drop_rx) = tokio::sync::oneshot::channel();
                let _ = started.send((name, drop_rx));
                async move {
                    let _signal = DropSignal(Some(drop_tx));
                    std::future::pending::<WatcherExit>().await
                }
            }
        };
        tokio::spawn(run_collectors(
            pool,
            Judge::forced("bot_can_handle"),
            move |kind, _cursor| {
                let _ = fetched.send(kind);
                async { Ok(None) }
            },
            watcher("imessage", started.clone()),
            watcher("mail", started),
        ))
    }

    /// Waits (bounded) until `fetched` reports `kind`.
    async fn fetch_of(
        fetched: &mut tokio::sync::mpsc::UnboundedReceiver<SourceKind>,
        kind: SourceKind,
    ) {
        tokio::time::timeout(Duration::from_secs(5), async {
            while fetched.recv().await.expect("the collectors run") != kind {}
        })
        .await
        .expect("bounded");
    }

    /// Q5 and F1: aborting a generation's collector task (a stand-down) aborts its imessage
    /// and mail watchers, and the next generation in the same process gets the gateway wakes.
    #[tokio::test]
    async fn a_stood_down_generation_stops_its_watchers_and_the_next_one_gets_gateway_wakes() {
        let limit = Duration::from_secs(5);
        let pool = crate::storage::memory().await.unwrap();
        let mut dropped = Vec::new();

        let (fetched_tx, mut fetched) = tokio::sync::mpsc::unbounded_channel();
        let (started_tx, mut started) = tokio::sync::mpsc::unbounded_channel();
        let first = generation(pool.clone(), fetched_tx, started_tx);
        for _ in 0..2 {
            let (_, drop_rx) = tokio::time::timeout(limit, started.recv())
                .await
                .expect("bounded")
                .unwrap();
            dropped.push(drop_rx);
        }
        fetch_of(&mut fetched, SourceKind::Slack).await;
        notify_gateway();
        fetch_of(&mut fetched, SourceKind::Slack).await;

        first.abort();
        assert!(first.await.unwrap_err().is_cancelled());
        for drop_rx in dropped {
            tokio::time::timeout(limit, drop_rx)
                .await
                .expect("bounded")
                .expect("the watcher was aborted");
        }
        tokio::time::timeout(limit, async { while fetched.recv().await.is_some() {} })
            .await
            .expect("the first generation's serve ended with it");

        let (fetched_tx, mut fetched) = tokio::sync::mpsc::unbounded_channel();
        let (started_tx, _started) = tokio::sync::mpsc::unbounded_channel();
        let second = generation(pool, fetched_tx, started_tx);
        // The startup collect, then a gateway wake that only this generation can receive.
        fetch_of(&mut fetched, SourceKind::Slack).await;
        notify_gateway();
        fetch_of(&mut fetched, SourceKind::Slack).await;
        second.abort();
        let _ = second.await;
        let slot = GATEWAY_EVENTS
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        assert!(
            slot.is_none(),
            "an ended generation leaves no gateway sender behind"
        );
    }

    struct FixedMail {
        messages: Vec<crate::inbox_mail::MailMessage>,
        seen_after: std::sync::Mutex<Vec<crate::inbox_mail::MailCursor>>,
    }

    #[async_trait::async_trait]
    impl crate::inbox_mail::MailSource for FixedMail {
        async fn inbox_since(
            &self,
            after: crate::inbox_mail::MailCursor,
            _limit: usize,
        ) -> Result<Vec<crate::inbox_mail::MailMessage>> {
            use crate::inbox_mail::MailCursor;
            self.seen_after.lock().unwrap().push(after);
            Ok(self
                .messages
                .iter()
                .filter(|m| match after {
                    MailCursor::Start => true,
                    MailCursor::Seq(seq) => m.seq > seq,
                    MailCursor::LegacyDate(at) => m.received_at > at,
                })
                .cloned()
                .collect())
        }
        async fn body(&self, _email_id: &str) -> Result<Option<String>> {
            Ok(None)
        }
        async fn arrival(&self) {
            std::future::pending::<()>().await
        }
    }

    /// Mail from every account comes through the installed source, and the stored cursor
    /// (unix seconds from the zele collector, RFC 3339 from the date collector, `seq:<n>` from
    /// now on) bounds the read.
    #[tokio::test]
    async fn mail_is_collected_from_the_mail_source_past_the_cursor() {
        let at = |s: &str| DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc);
        let message =
            |account: &str, id: &str, when: &str, seq: i64| crate::inbox_mail::MailMessage {
                account_id: account.into(),
                account_email: format!("{account}@example.com"),
                email_id: id.into(),
                message_id: format!("<{id}@x>"),
                sender: "s@example.com".into(),
                subject: "hi".into(),
                snippet: "hello".into(),
                received_at: at(when),
                category: None,
                seq,
            };
        let source = FixedMail {
            messages: vec![
                message("a", "old", "2026-10-21T00:00:00Z", 1),
                message("b", "new", "2026-10-22T01:00:00Z", 2),
                // Arrived after "new" but dated before it: the sequence cursor still collects it.
                message("a", "late", "2026-10-20T00:00:00Z", 3),
            ],
            seen_after: Default::default(),
        };
        let legacy_cursor = at("2026-10-21T12:00:00Z").timestamp().to_string();
        let (items, cursor) = fetch_mail_from(&source, Some(&legacy_cursor))
            .await
            .unwrap();
        assert_eq!(
            items
                .iter()
                .map(|i| i.source_ref.as_str())
                .collect::<Vec<_>>(),
            ["b:new"]
        );
        assert_eq!(cursor, "seq:2");
        assert_eq!(
            source.seen_after.lock().unwrap()[0],
            crate::inbox_mail::MailCursor::LegacyDate(at("2026-10-21T12:00:00Z"))
        );
        let (items, cursor) = fetch_mail_from(&source, Some(&cursor)).await.unwrap();
        assert_eq!(
            items
                .iter()
                .map(|i| i.source_ref.as_str())
                .collect::<Vec<_>>(),
            ["a:late"]
        );
        assert_eq!(cursor, "seq:3");
    }

    #[tokio::test]
    async fn a_burst_of_mail_events_collapses_into_one_fetch_plus_one_trailing() {
        let pool = crate::storage::memory().await.unwrap();
        let (events, mut receiver) = watcher_channel();
        let fetched = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = fetched.clone();
        let mut fetch = move |kind: SourceKind, _cursor: Option<String>| {
            seen.lock()
                .unwrap()
                .push((kind, tokio::time::Instant::now()));
            async move { Ok(None) }
        };
        let sender = events.clone();
        let feeder = tokio::spawn(async move {
            for _ in 0..6 {
                sender.send(InboxWatcherEvent::Mail).await.unwrap();
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            sender
                .send(InboxWatcherEvent::IMessage { rowid: Some(1) })
                .await
                .unwrap();
            tokio::time::sleep(Duration::from_millis(400)).await;
        });
        let serve_task = tokio::spawn(async move {
            serve_coalesced(
                pool,
                &mut receiver,
                Judge::forced("bot_can_handle"),
                &mut fetch,
                Duration::from_millis(250),
            )
            .await
        });
        feeder.await.unwrap();
        drop(events);
        serve_task.await.unwrap().unwrap();
        let fetched = fetched.lock().unwrap().clone();
        let mail: Vec<_> = fetched
            .iter()
            .filter(|(kind, _)| *kind == SourceKind::Mail)
            .collect();
        assert_eq!(mail.len(), 2, "{fetched:?}");
        assert!(mail[1].1 - mail[0].1 >= Duration::from_millis(240));
        assert_eq!(
            fetched
                .iter()
                .filter(|(kind, _)| *kind == SourceKind::Imessage)
                .count(),
            1
        );
    }

    #[tokio::test]
    async fn a_failing_judge_leaves_items_pending_and_the_loop_keeps_serving() {
        let pool = crate::storage::memory().await.unwrap();
        let (events, receiver) = watcher_channel();
        events.try_send(InboxWatcherEvent::Mail).unwrap();
        events
            .try_send(InboxWatcherEvent::IMessage { rowid: Some(1) })
            .unwrap();
        drop(events);
        let fetched = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = fetched.clone();
        serve(
            pool.clone(),
            receiver,
            Judge::forced("not-an-option"),
            move |kind, _cursor| {
                seen.lock().unwrap().push(kind);
                let source = match kind {
                    SourceKind::Mail => "mail",
                    _ => "imessage",
                };
                async move {
                    Ok(Some((
                        vec![SourceItem {
                            source,
                            source_ref: format!("{source}-1"),
                            snippet: "hello".into(),
                            received_at: Utc::now(),
                            thread_ref: None,
                            author: None,
                            title: None,
                            link: None,
                            room_type: None,
                            mail_categories: Vec::new(),
                        }],
                        String::new(),
                    )))
                }
            },
        )
        .await
        .expect("a judge failure must not end serve");
        assert_eq!(
            *fetched.lock().unwrap(),
            [SourceKind::Mail, SourceKind::Imessage]
        );
        let stored: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM inbox_items")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(stored, 2);
    }

    #[test]
    fn structured_output_accepts_json_ndjson_yaml_and_empty() {
        use serde_json::json;
        assert_eq!(decode_structured_output(b"", "x").unwrap(), json!([]));
        assert_eq!(decode_structured_output(b" \n", "x").unwrap(), json!([]));
        assert_eq!(
            decode_structured_output(br#"[{"id":1}]"#, "x").unwrap(),
            json!([{"id": 1}])
        );
        assert_eq!(
            decode_structured_output(b"{\"id\":1}\n{\"id\":2}\n", "imsg").unwrap(),
            json!([{"id": 1}, {"id": 2}])
        );
        let yaml =
            b"summary: 1 thread\nnext_page: null\nitems:\n  - thread_id: t1\n    subject: Hi\n";
        let value = decode_structured_output(yaml, "zele").unwrap();
        assert_eq!(value["items"][0]["thread_id"], json!("t1"));
        let error = decode_structured_output(b"authorization denied (code: 23)\n", "imsg")
            .unwrap_err()
            .to_string();
        assert!(error.contains("invalid structured output"), "{error}");
        assert!(!error.contains("authorization"), "{error}");
    }

    #[test]
    fn events_select_the_gateway_source_and_the_clis_match() {
        assert_eq!(
            filter_sources(&InboxWatcherEvent::GatewayMessage),
            &[SourceKind::Discord, SourceKind::Slack]
        );
        assert_eq!(
            filter_sources(&InboxWatcherEvent::Periodic),
            &[SourceKind::Kakao]
        );
        assert_eq!(
            filter_sources(&InboxWatcherEvent::Github),
            &[SourceKind::Github]
        );
        assert_eq!(
            imsg_watch_args(Some(9)),
            ["watch", "--json", "--since-rowid", "9"]
        );
        assert_eq!(parse_imsg_watch_line(r#"{"rowid":12}"#), Some(12));
        assert_eq!(piratetalk_url_from(None), None);
        assert_eq!(piratetalk_url_from(Some("  ")), None);
        assert_eq!(
            piratetalk_url_from(Some(" https://bridge.example/ ")).as_deref(),
            Some("https://bridge.example")
        );
        assert_eq!(KAKAO_FIRST, Duration::from_secs(120));
        assert_eq!(GITHUB_EVERY, Duration::from_secs(300));
        assert!(github_enabled_from(Some("on")));
        assert!(!github_enabled_from(None));
    }

    #[tokio::test]
    async fn a_full_channel_does_not_block_a_gateway_message() {
        let (tx, _rx) = watcher_channel();
        for _ in 0..64 {
            tx.try_send(InboxWatcherEvent::Startup).unwrap();
        }
        assert!(on_gateway_message(&tx));
    }

    #[tokio::test]
    async fn an_imessage_event_commits_and_triages_without_a_digest_or_a_generic_proposal() {
        let pool = crate::storage::memory().await.unwrap();
        let now = DateTime::parse_from_rfc3339("2026-10-22T03:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let chats = serde_json::json!([{"id": 7, "last_message_at": "2026-10-22T02:00:00Z", "name": "Ada"}]);
        let history = serde_json::json!([{"id": "4", "text": "ping the owner", "created_at": "2026-10-22T02:00:00Z", "is_from_me": false}]);
        let (items, cursor) =
            imessage_items(&chats, &[("7".into(), history.clone())], None).unwrap();
        assert_eq!(items.len(), 1);
        let judge = Judge::forced("bot_can_handle");
        let kept = ingest_parsed(&pool, SourceKind::Imessage, items, &cursor, &judge, now)
            .await
            .unwrap();
        assert_eq!(kept, 1);
        let class: String = sqlx::query_scalar("SELECT class FROM inbox_decisions")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(class, "bot");
        let proposals: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM action_proposals WHERE origin = 'inbox'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(
            proposals, 0,
            "omo proposes only a concrete action, never a generic one"
        );
        let digests: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM inbox_digests")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(digests, 0, "no digest per ingest");
        let stored: String =
            sqlx::query_scalar("SELECT cursor FROM inbox_cursors WHERE source = 'imessage'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(stored, cursor);
        let again = ingest_parsed(
            &pool,
            SourceKind::Imessage,
            imessage_items(&chats, &[("7".into(), history)], None)
                .unwrap()
                .0,
            &cursor,
            &judge,
            now,
        )
        .await
        .unwrap();
        assert_eq!(again, 0);
        let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM inbox_items")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(rows, 1);
    }

    #[test]
    fn watcher_backoff_doubles_until_the_cap_and_auth_does_not_reset() {
        let mut backoff = Backoff::default();
        assert_eq!(
            backoff.step(WatcherRun::Failed, Duration::from_secs(1)),
            Duration::from_secs(5)
        );
        assert_eq!(
            backoff.step(WatcherRun::Failed, Duration::from_secs(1)),
            Duration::from_secs(10)
        );
        assert!(is_auth_failure("invalid_grant: token expired"));
        assert!(!is_auth_failure("connection reset"));
        assert!(inbox_enabled());
    }

    #[tokio::test]
    async fn collection_runs_the_imsg_and_github_commands_and_a_gateway_row() {
        let root = std::env::temp_dir().join(format!("ferryx-inbox-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let script = root.join(if cfg!(windows) {
            "source.cmd"
        } else {
            "source"
        });
        std::fs::write(
            &script,
            "#!/bin/sh\nif [ \"$1\" = chats ]; then printf '%s\\n' '[{\"id\":7,\"last_message_at\":\"2026-10-22T02:00:00Z\",\"name\":\"Ada\"}]'; elif [ \"$1\" = history ]; then printf '%s\\n' '[{\"id\":\"4\",\"text\":\"ping the owner\",\"created_at\":\"2026-10-22T02:00:00Z\",\"is_from_me\":false}]'; elif [ \"$2\" = graphql ]; then printf '%s\\n' '{\"data\":{\"search\":{\"nodes\":[]}}}'; else printf '%s\\n' '[]'; fi\n",
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(&script).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&script, perms).unwrap();
        }
        let program = script.to_string_lossy().into_owned();
        #[cfg(windows)]
        std::fs::write(
            &script,
            r#"@echo off
if "%~1"=="chats" goto chats
if "%~1"=="history" goto history
if "%~2"=="graphql" goto graphql
echo []
exit /b 0
:chats
echo [{"id":7,"last_message_at":"2026-10-22T02:00:00Z","name":"Ada"}]
exit /b 0
:history
echo [{"id":"4","text":"ping the owner","created_at":"2026-10-22T02:00:00Z","is_from_me":false}]
exit /b 0
:graphql
echo {"data":{"search":{"nodes":[]}}}
exit /b 0
"#
            .replace('\n', "\r\n"),
        )
        .unwrap();
        let (items, _) = fetch_imessage_with(&program, None).await.unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].snippet, "ping the owner");
        let (github, _) = fetch_github_with(&program, None).await.unwrap();
        assert!(github.is_empty());
        let pool = crate::storage::memory().await.unwrap();
        note_gateway(
            &pool,
            &crate::chat::router::Inbound {
                platform: "slack".into(),
                guild_id: None,
                channel_id: "C1".into(),
                thread_id: None,
                user_id: "U1".into(),
                text: "from slack".into(),
                parent_chat_id: None,
                reply_to_message_id: None,
                event_id: Some("evt-1".into()),
            },
            "U0OWNER",
        )
        .await
        .unwrap();
        note_gateway(
            &pool,
            &crate::chat::router::Inbound {
                platform: "slack".into(),
                guild_id: None,
                channel_id: "D1".into(),
                thread_id: None,
                user_id: "U0OWNER".into(),
                text: "the owner asking the bot".into(),
                parent_chat_id: None,
                reply_to_message_id: None,
                event_id: Some("evt-2".into()),
            },
            "U0OWNER",
        )
        .await
        .unwrap();
        let stored = fetch_kind(&pool, SourceKind::Slack, None)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            stored.0.len(),
            1,
            "the owner's own message is not an inbox item"
        );
        assert_eq!(stored.0[0].snippet, "from slack");
        assert_eq!(stored.0[0].author.as_deref(), Some("U1"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(any(feature = "hub-slack", feature = "hub-discord", feature = "hub-voice"))]
    #[tokio::test]
    async fn kakao_collects_a_room_page_and_keeps_the_newest_id() {
        let app = axum::Router::new()
            .route(
                "/api/rooms",
                axum::routing::get(|| async {
                    axum::Json(serde_json::json!([{
                        "chatId": "room-1",
                        "title": "Ada",
                        "type": "DirectChat",
                        "unreadCount": 1,
                        "lastReadLogId": "3991252053365784577"
                    }, {
                        "chatId": "room-2",
                        "title": "Plus",
                        "type": "PlusChat",
                        "unreadCount": 0
                    }]))
                }),
            )
            .route(
                "/api/rooms/{id}/messages",
                axum::routing::get(
                    |query: axum::extract::Query<std::collections::HashMap<String, String>>| async move {
                        if query.contains_key("before_id") {
                            axum::Json(serde_json::json!([]))
                        } else {
                            axum::Json(serde_json::json!([{
                                "id": "m9",
                                "text": "kakao ping",
                                "time": 1_761_100_000
                            }]))
                        }
                    },
                ),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let pool = crate::storage::memory().await.unwrap();
        let (items, cursor) = fetch_kakao_at(
            &pool,
            &format!("http://{addr}"),
            Some("room-1,room-2"),
            None,
        )
        .await
        .unwrap();
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].snippet, "kakao ping");
        assert_eq!(items[0].room_type.as_deref(), Some("DirectChat"));
        assert!(cursor.contains("m9"));
        // Each room's read state is stored as reported; a room without a read id keeps NULL.
        let reads: Vec<(String, Option<String>, Option<i64>)> = sqlx::query_as(
            "SELECT room_id, last_read_log_id, unread_count FROM kakao_room_reads ORDER BY room_id",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(
            reads,
            [
                (
                    "room-1".to_owned(),
                    Some("3991252053365784577".to_owned()),
                    Some(1)
                ),
                ("room-2".to_owned(), None, Some(0)),
            ]
        );
        // An unchanged room is not rewritten.
        let stamp: String =
            sqlx::query_scalar("SELECT updated_at FROM kakao_room_reads WHERE room_id = 'room-1'")
                .fetch_one(&pool)
                .await
                .unwrap();
        sqlx::query("UPDATE kakao_room_reads SET updated_at = 'kept' WHERE room_id = 'room-1'")
            .execute(&pool)
            .await
            .unwrap();
        fetch_kakao_at(&pool, &format!("http://{addr}"), None, Some(&cursor))
            .await
            .unwrap();
        let again: String =
            sqlx::query_scalar("SELECT updated_at FROM kakao_room_reads WHERE room_id = 'room-1'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(again, "kept", "was {stamp}");
        // A read state that cannot be stored does not stop the collection pass.
        sqlx::query("DROP TABLE kakao_room_reads")
            .execute(&pool)
            .await
            .unwrap();
        let (items, _) = fetch_kakao_at(&pool, &format!("http://{addr}"), None, None)
            .await
            .unwrap();
        assert_eq!(items.len(), 2);
    }

    #[tokio::test]
    async fn unchanged_cursor_writes_zero_wal_bytes_and_watcher_heartbeat_refreshes_timestamp() {
        let dir = std::env::temp_dir().join(format!(
            "ferryx-inbox-wal-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("hub.sqlite");
        let wal = dir.join("hub.sqlite-wal");
        let pool = crate::storage::connect(&db).await.unwrap();
        let big_cursor = format!(r#"{{"room":"{}"}}"#, "9".repeat(8192));

        store_cursor(&pool, "kakao", &big_cursor).await.unwrap();
        let cursor_ts: String =
            sqlx::query_scalar("SELECT updated_at FROM inbox_cursors WHERE source = 'kakao'")
                .fetch_one(&pool)
                .await
                .unwrap();
        let wal_after_init = std::fs::metadata(&wal).map(|m| m.len()).unwrap_or(0);

        for _ in 0..50 {
            store_cursor(&pool, "kakao", &big_cursor).await.unwrap();
        }
        let cursor_ts_after: String =
            sqlx::query_scalar("SELECT updated_at FROM inbox_cursors WHERE source = 'kakao'")
                .fetch_one(&pool)
                .await
                .unwrap();
        let wal_after_repeats = std::fs::metadata(&wal).map(|m| m.len()).unwrap_or(0);

        assert_eq!(cursor_ts_after, cursor_ts);
        assert_eq!(wal_after_repeats, wal_after_init);

        // Watcher heartbeat must still refresh updated_at so liveness reporting stays current.
        let old_health_ts = "2026-01-01T00:00:00Z";
        sqlx::query(
            "INSERT INTO inbox_watcher_health(source, status, detail, updated_at) VALUES('mail', 'running', NULL, ?)",
        )
        .bind(old_health_ts)
        .execute(&pool)
        .await
        .unwrap();
        write_watcher_health(&pool, "mail", "running", None).await;
        let refreshed_health_ts: String =
            sqlx::query_scalar("SELECT updated_at FROM inbox_watcher_health WHERE source = 'mail'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_ne!(refreshed_health_ts, old_health_ts);

        // Real cursor and health changes must persist.
        store_cursor(&pool, "kakao", r#"{"room":"next"}"#)
            .await
            .unwrap();
        write_watcher_health(&pool, "mail", "failed", Some("auth error")).await;
        let new_cursor: String =
            sqlx::query_scalar("SELECT cursor FROM inbox_cursors WHERE source = 'kakao'")
                .fetch_one(&pool)
                .await
                .unwrap();
        let (new_status, new_detail): (String, Option<String>) =
            sqlx::query_as("SELECT status, detail FROM inbox_watcher_health WHERE source = 'mail'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(new_cursor, r#"{"room":"next"}"#);
        assert_eq!(new_status, "failed");
        assert_eq!(new_detail.as_deref(), Some("auth error"));

        crate::storage::close_fully(&pool).await;
        let _ = std::fs::remove_dir_all(&dir);
    }
}
