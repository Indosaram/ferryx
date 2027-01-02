//! Action loop and effect execution.
//!
//! `OMON_ACTION_LOOP_ENABLED` arms the coalesce loop that turns unseen inbox rows into
//! one `action_loop` lane event. `OMON_APPROVAL_LEDGER_ENABLED` is what lets a proposal
//! run: a read, an allowlisted signature, or yolo on a clean action. Spend, delete,
//! protected git, and a tainted outward action stay pending until the owner approves.
//! `verified` is written only after the calendar command prints the item key back.
use std::time::Duration;

use chrono::{DateTime, Timelike, Utc};
use serde_json::Value;
use sqlx::SqlitePool;

use crate::effect::{classify_command, requires_always_ask, Effect};
use crate::error::{HubError, Result};
use crate::storage::{now_rfc3339, WriteTx};

pub const ENABLED_ENV: &str = "OMON_ACTION_LOOP_ENABLED";
pub const LEDGER_ENV: &str = "OMON_APPROVAL_LEDGER_ENABLED";
pub const DAILY_CAP_ENV: &str = "OMON_ACTION_LOOP_DAILY_CAP";
pub const CALENDAR_CMD_ENV: &str = "OMON_ACTION_LOOP_CALENDAR_CMD";
pub const DEFAULT_DAILY_CAP: i64 = 24;
pub const COALESCE_WINDOW: Duration = Duration::from_secs(120);
/// A quiet batch starts a lead turn of its own this long after it was written.
pub const BATCH_DUE_AFTER: Duration = Duration::from_secs(30 * 60);
/// An item the lead got and left open this long is given once more, then closed as unanswered.
pub const UNANSWERED_AFTER: Duration = Duration::from_secs(24 * 60 * 60);
/// An inbox item older than this is not an action-loop candidate, and an item still not handed
/// to the lead after this long is closed as `failed`. Without it, the 2026-10-23 migration
/// backlog (7,951 enqueued rows) kept coming back to the lead lane every 30 minutes.
pub const MAX_ITEM_AGE: Duration = Duration::from_secs(72 * 60 * 60);
pub const MAX_LISTED_ITEMS: usize = 20;
pub const DEFAULT_CALENDAR_CMD: &str = "zele";

pub fn flag_on(raw: Option<&str>) -> bool {
    matches!(
        raw.map(|value| value.trim().to_ascii_lowercase())
            .as_deref(),
        Some("1" | "true" | "yes" | "on")
    )
}

pub fn action_loop_enabled() -> bool {
    flag_on(crate::hub_env::var(ENABLED_ENV).ok().as_deref())
}

pub fn approval_ledger_enabled() -> bool {
    flag_on(crate::hub_env::var(LEDGER_ENV).ok().as_deref())
}

pub fn daily_cap_from_env() -> i64 {
    crate::hub_env::var(DAILY_CAP_ENV)
        .ok()
        .and_then(|value| value.trim().parse().ok())
        .filter(|value| *value > 0)
        .unwrap_or(DEFAULT_DAILY_CAP)
}

#[derive(Clone, Debug)]
struct LoopItem {
    item_key: String,
    kind: String,
    source: String,
    line: String,
    link: Option<String>,
    attempts: i64,
}

impl LoopItem {
    /// One readable line per item: `[카톡 · 봇 처리] 여신님: <message> [inbox:i1]` (`[KakaoTalk ·
    /// Bot can handle]` for an English owner). The owner sees this text in the turn status
    /// message, so it carries no internal kind names; the trailing id is what the lead closes
    /// the item by.
    fn format_entry(&self) -> String {
        let source = source_label(&self.source);
        let tag = match kind_label(&self.kind) {
            Some(kind) => format!("[{source} · {kind}]"),
            None => format!("[{source}]"),
        };
        let link = match &self.link {
            Some(link) if !link.is_empty() => format!(" ({link})"),
            _ => String::new(),
        };
        format!("{tag} {}{link} [{}]", self.line, self.item_key)
    }
}

fn source_label(source: &str) -> &str {
    crate::owner_alert::source_label(source)
}

fn kind_label(kind: &str) -> Option<&'static str> {
    let locale = crate::locale::current();
    match kind {
        "inbox_bot" => Some(locale.pick("봇 처리", "Bot can handle")),
        "inbox_owner" => Some(locale.pick("대표 확인 필요", "Needs you")),
        _ => None,
    }
}

/// Kakao rows carry the room name as both author and title, so the message itself is in
/// the snippet; mail rows carry a real subject.
fn item_text(author: &str, title: &str, snippet: &str) -> String {
    let title = title.trim();
    if title.is_empty() || title == author.trim() {
        one_line(snippet, 120)
    } else {
        one_line(title, 120)
    }
}

/// The triage reason is worth showing only when it says something beyond the class token.
fn readable_reason(reason: &str) -> Option<String> {
    let reason = reason.trim();
    let raw = reason.is_empty()
        || crate::autonomy::TRIAGE_OPTIONS.contains(&reason)
        || matches!(reason, "bot" | "owner" | "bot can reply");
    (!raw).then(|| one_line(reason, 80))
}

#[derive(sqlx::FromRow)]
struct ReadyProposal {
    id: i64,
    signature: String,
    effect: String,
    summary: String,
    payload_json: String,
    tainted: i64,
    state: String,
    session_key: String,
}

pub struct ActionLoop {
    pub pool: SqlitePool,
    pub lead_session_key: String,
    /// Where owner alerts go (the Slack home channel or the owner DM). Falls back to the lead.
    pub owner_session_key: Option<String>,
    pub daily_cap: i64,
    pub coalesce_window: Duration,
}

impl ActionLoop {
    pub fn new(pool: SqlitePool, lead_session_key: impl Into<String>) -> Self {
        Self {
            pool,
            lead_session_key: lead_session_key.into(),
            owner_session_key: None,
            daily_cap: daily_cap_from_env(),
            coalesce_window: COALESCE_WINDOW,
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn with_cap(mut self, cap: i64) -> Self {
        self.daily_cap = cap;
        self
    }

    /// Unseen inbox rows become `enqueued` outcomes on one lane event per
    /// [`MAX_LISTED_ITEMS`] of them.
    /// A full daily cap leaves them unseen so the next flush can still emit them.
    pub async fn flush(&self, now: DateTime<Utc>) -> Result<Option<i64>> {
        let owner = self
            .owner_session_key
            .as_deref()
            .unwrap_or(&self.lead_session_key);
        let _ = crate::owner_alert::sweep(&self.pool, owner, now).await?;
        let mut items = unseen_inbox(&self.pool, now).await?;
        items.extend(requeue_stale(&self.pool, now).await?);
        let foreign = foreign_lead_items(&self.pool, &self.lead_session_key).await?;
        let stamp = now.to_rfc3339();
        let mut owned = Vec::new();
        for item in items {
            // An item that ran is closed, and one the lead holds is due again only through
            // `requeue_stale`: listing either would hand the lead the same notice.
            let closed: Option<String> = sqlx::query_scalar(
                "SELECT status FROM action_loop_outcomes WHERE item_key = ?
                   AND (status IN ('executed', 'verified')
                        OR (status = 'enqueued' AND delivered_at_ms > ?))",
            )
            .bind(&item.item_key)
            .bind(unanswered_cutoff_ms(now))
            .fetch_optional(&self.pool)
            .await?;
            if closed.is_some() || foreign.iter().any(|key| key == &item.item_key) {
                sqlx::query(
                    "INSERT INTO action_loop_seen(item_key, seen_at) VALUES(?,?)
                     ON CONFLICT(item_key) DO NOTHING",
                )
                .bind(&item.item_key)
                .bind(&stamp)
                .execute(&self.pool)
                .await?;
                continue;
            }
            owned.push(item);
        }
        let items = owned;
        if items.is_empty() {
            return Ok(None);
        }
        let locale = crate::locale::current();
        let start = locale.day_start(locale.local_date(now));
        let end = start + chrono::Duration::days(1);
        let today: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM lane_events WHERE kind = 'action_loop' AND lead_session_key = ? AND created_at >= ? AND created_at < ?",
        )
        .bind(&self.lead_session_key)
        .bind(start.to_rfc3339())
        .bind(end.to_rfc3339())
        .fetch_one(&self.pool)
        .await?;
        let room = usize::try_from(self.daily_cap - today).unwrap_or(0);
        if room == 0 {
            return Ok(None);
        }
        let release_at = in_quiet_hours(now).then(|| next_0800(now).to_rfc3339());
        let mut tx = self.pool.begin_write().await?;
        let mut first = None;
        for batch in items.chunks(MAX_LISTED_ITEMS).take(room) {
            let event_id = enqueue_batch(
                &mut tx,
                &self.lead_session_key,
                batch,
                now,
                release_at.as_deref(),
            )
            .await?;
            first.get_or_insert(event_id);
        }
        tx.commit().await?;
        Ok(first)
    }

    /// Runs proposals the ledger allows, then writes an `action_report` event.
    pub async fn execute_ready(&self, ledger_on: bool) -> Result<usize> {
        let rows: Vec<ReadyProposal> = sqlx::query_as(
            "SELECT id, signature, effect, summary, payload_json, tainted, state, session_key
             FROM action_proposals
             WHERE state IN ('pending', 'approved', 'auto_allowed')
             ORDER BY id",
        )
        .fetch_all(&self.pool)
        .await?;
        let mut ran = 0usize;
        for row in rows {
            let ReadyProposal {
                id,
                signature,
                effect,
                summary,
                payload_json,
                tainted,
                state,
                session_key,
            } = row;
            let key = format!("proposal:{id}");
            let done: Option<String> = sqlx::query_scalar(
                "SELECT status FROM action_loop_outcomes WHERE item_key = ? AND status IN ('executed', 'verified', 'failed')",
            )
            .bind(&key)
            .fetch_optional(&self.pool)
            .await?;
            if done.is_some() {
                continue;
            }
            let payload: Value = serde_json::from_str(&payload_json).unwrap_or(Value::Null);
            let command = payload
                .get("command")
                .or_else(|| payload.get("script"))
                .and_then(Value::as_str)
                .map(str::to_owned);
            let class = classify_command(command.as_deref().unwrap_or(&summary), None);
            let parsed = effect.parse::<Effect>().unwrap_or(class.effect);
            let yolo_on = crate::ledger::yolo(&self.pool, &session_key).await?;
            let listed = crate::ledger::is_allowed(&self.pool, &signature).await?;
            let destructive = crate::security::destructive_or_external(
                Some(parsed),
                command.as_deref().unwrap_or(&summary),
            )
            .is_some();
            let rule = crate::supervisor::autonomy_rules::decide_command(
                &self.pool,
                "",
                command.as_deref().unwrap_or(&summary),
                parsed,
                tainted != 0,
            )
            .await?;
            let ruled = rule == crate::supervisor::autonomy_rules::Decision::Allow;
            if rule == crate::supervisor::autonomy_rules::Decision::Deny
                || !(ruled
                    || may_execute(
                        state.as_str(),
                        parsed,
                        tainted != 0,
                        ledger_on,
                        listed,
                        yolo_on,
                        destructive,
                    ))
            {
                continue;
            }
            let Some(command) = command else {
                continue;
            };
            let approved = state == "approved" || listed || ruled;
            let outcome =
                crate::tool_exec::run_allowed(&command, approved || parsed == Effect::Read).await;
            let (status, detail) = match &outcome {
                Ok(output) => ("executed", output.clone()),
                Err(error) => ("failed", error.to_string()),
            };
            let stamp = now_rfc3339();
            let body = format!("{status} {key}: {detail}");
            let event_id = insert_event(
                &self.pool,
                &self.lead_session_key,
                "action_report",
                &body,
                None,
            )
            .await?;
            sqlx::query(
                "INSERT INTO action_loop_outcomes(item_key, lane_event_id, kind, source, line, status, detail, attempts, enqueued_at, updated_at)
                 VALUES(?,?, 'proposal', 'ledger', ?, ?, ?, 1, ?, ?)
                 ON CONFLICT(item_key) DO UPDATE SET status = excluded.status, detail = excluded.detail, lane_event_id = excluded.lane_event_id, updated_at = excluded.updated_at",
            )
            .bind(&key)
            .bind(event_id)
            .bind(&command)
            .bind(status)
            .bind(&detail)
            .bind(&stamp)
            .bind(&stamp)
            .execute(&self.pool)
            .await?;
            if state == "pending" {
                sqlx::query("UPDATE action_proposals SET state = 'auto_allowed', decided_at = ? WHERE id = ?")
                    .bind(&stamp)
                    .bind(id)
                    .execute(&self.pool)
                    .await?;
            }
            ran += 1;
        }
        Ok(ran)
    }

    /// Coalesces for `coalesce_window`, then flushes and executes until the task is aborted.
    pub async fn serve(self) -> Result<()> {
        match retire_unfiltered_kakao_backlog(&self.pool).await {
            Ok(0) => {}
            Ok(count) => tracing::info!(
                items = count,
                "KakaoTalk items triaged before the omo prefilter were retired from the action loop"
            ),
            Err(error) => tracing::warn!(%error, "unfiltered KakaoTalk backlog was not retired"),
        }
        let mut deadline: Option<tokio::time::Instant> = None;
        let mut sweep = tokio::time::interval(Duration::from_secs(30));
        sweep.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        sweep.tick().await;
        loop {
            let sleep_fut = async {
                match deadline {
                    Some(at) => tokio::time::sleep_until(at).await,
                    None => std::future::pending::<()>().await,
                }
            };
            tokio::select! {
                _ = sleep_fut => {
                    deadline = None;
                    if let Err(error) = self.flush(Utc::now()).await {
                        tracing::warn!(%error, "action loop flush failed");
                    }
                    let ledger_on = approval_ledger_enabled();
                    if let Err(error) = self.execute_ready(ledger_on).await {
                        tracing::warn!(%error, "action loop effect pass failed");
                    }
                }
                _ = sweep.tick() => {
                    // Owner items do not ride the action loop, so they are alerted here too.
                    let owner = self
                        .owner_session_key
                        .as_deref()
                        .unwrap_or(&self.lead_session_key);
                    if let Err(error) =
                        crate::owner_alert::sweep(&self.pool, owner, Utc::now()).await
                    {
                        tracing::warn!(%error, "owner alert sweep failed");
                    }
                    let now = Utc::now();
                    // A failed query counts as nothing pending; the next sweep asks again.
                    let pending = !unseen_inbox(&self.pool, now)
                        .await
                        .inspect_err(|error| tracing::warn!(%error, "unseen inbox query failed"))
                        .unwrap_or_default()
                        .is_empty()
                        || unanswered_due(&self.pool, &self.lead_session_key, now)
                            .await
                            .inspect_err(|error| {
                                tracing::warn!(%error, "unanswered outcome query failed");
                            })
                            .unwrap_or_default();
                    if pending && deadline.is_none() {
                        deadline = Some(tokio::time::Instant::now() + self.coalesce_window);
                    }
                }
            }
        }
    }
}

pub async fn serve(pool: SqlitePool, lead: String) -> Result<()> {
    ActionLoop::new(pool, lead).serve().await
}

/// The action loop with owner alerts addressed to a real chat session (a storage key),
/// not the lead lane name, which no transport can deliver to.
pub async fn serve_with_owner(
    pool: SqlitePool,
    lead: String,
    owner_session_key: String,
) -> Result<()> {
    let mut action_loop = ActionLoop::new(pool, lead);
    action_loop.owner_session_key = Some(owner_session_key);
    action_loop.serve().await
}

fn may_execute(
    state: &str,
    effect: Effect,
    tainted: bool,
    ledger_on: bool,
    allowlisted: bool,
    yolo_on: bool,
    destructive: bool,
) -> bool {
    // A destructive or external action runs only on the owner's own approval of it.
    if destructive {
        return state == "approved";
    }
    if state == "approved" || allowlisted {
        return true;
    }
    if !ledger_on {
        return state == "auto_allowed";
    }
    if requires_always_ask(effect, tainted) {
        return false;
    }
    if state == "auto_allowed" || effect == Effect::Read {
        return true;
    }
    yolo_on && !tainted && effect.allows_class_precedent()
}

/// Before 08:00 in the owner's time zone.
pub fn in_quiet_hours(now: DateTime<Utc>) -> bool {
    crate::locale::current().local_hour(now) < 8
}

/// The next 08:00 in the owner's time zone.
fn next_0800(now: DateTime<Utc>) -> DateTime<Utc> {
    let zone = crate::locale::current().timezone;
    let local = now.with_timezone(&zone);
    let eight = chrono::NaiveTime::from_hms_opt(8, 0, 0).unwrap_or_default();
    let date = if local.hour() < 8 {
        local.date_naive()
    } else {
        local.date_naive() + chrono::Duration::days(1)
    };
    date.and_time(eight)
        .and_local_timezone(zone)
        .earliest()
        .map(|at| at.with_timezone(&Utc))
        .unwrap_or(now)
}

/// Writes one batch: its lane event, due time and `enqueued` items. A batch without an owner or
/// urgent item is quiet and starts its own turn once [`BATCH_DUE_AFTER`] has passed.
async fn enqueue_batch(
    conn: &mut sqlx::SqliteConnection,
    lead: &str,
    batch: &[LoopItem],
    now: DateTime<Utc>,
    release_at: Option<&str>,
) -> Result<i64> {
    let mut body = batch
        .iter()
        .map(LoopItem::format_entry)
        .collect::<Vec<_>>()
        .join("\n");
    body.push('\n');
    body.push_str(&crate::locale::text(
        "항목마다 action_item_resolve로 닫아 주세요(goal, dismissed, told_owner).",
        "Close every item with action_item_resolve (goal, dismissed or told_owner).",
    ));
    let identity = batch
        .iter()
        .map(|item| item.item_key.as_str())
        .collect::<Vec<_>>()
        .join(",");
    let attempts = batch
        .iter()
        .map(|item| item.attempts.to_string())
        .collect::<Vec<_>>()
        .join(",");
    let wake = batch
        .iter()
        .any(|item| item.kind == "inbox_owner" || item.kind == "inbox_urgent");
    let due = (!wake).then(|| now.timestamp_millis() + BATCH_DUE_AFTER.as_millis() as i64);
    let stamp = now.to_rfc3339();
    let event_id = sqlx::query(
        "INSERT INTO lane_events(lane_key, lead_session_key, kind, body, created_at, release_at, subject_id, state_id, wake_policy, batch_due_at_ms)
         VALUES(NULL,?,'action_loop',?,?,?,?,?,?,?)",
    )
    .bind(lead)
    .bind(&body)
    .bind(&stamp)
    .bind(release_at)
    .bind(format!("action_loop:{identity}"))
    .bind(attempts)
    .bind(if wake { "wake" } else { "quiet" })
    .bind(due)
    .execute(&mut *conn)
    .await?
    .last_insert_rowid();
    for item in batch {
        sqlx::query(
            "INSERT INTO action_loop_seen(item_key, seen_at) VALUES(?,?)
             ON CONFLICT(item_key) DO NOTHING",
        )
        .bind(&item.item_key)
        .bind(&stamp)
        .execute(&mut *conn)
        .await?;
        sqlx::query(
            "INSERT INTO action_loop_outcomes(item_key, lane_event_id, kind, source, line, link, status, attempts, enqueued_at, updated_at)
             VALUES(?,?,?,?,?,?, 'enqueued', ?,?,?)
             ON CONFLICT(item_key) DO UPDATE SET
                attempts = excluded.attempts,
                lane_event_id = excluded.lane_event_id,
                status = 'enqueued',
                delivered_at_ms = NULL,
                updated_at = excluded.updated_at
             WHERE action_loop_outcomes.status NOT IN ('executed', 'verified')",
        )
        .bind(&item.item_key)
        .bind(event_id)
        .bind(&item.kind)
        .bind(&item.source)
        .bind(&item.line)
        .bind(&item.link)
        .bind(item.attempts)
        .bind(&stamp)
        .bind(&stamp)
        .execute(&mut *conn)
        .await?;
    }
    Ok(event_id)
}

async fn foreign_lead_items(pool: &SqlitePool, lead: &str) -> Result<Vec<String>> {
    let rows = sqlx::query_scalar(
        "SELECT o.item_key FROM action_loop_outcomes o
         JOIN lane_events e ON e.id = o.lane_event_id
         WHERE e.lead_session_key <> ?",
    )
    .bind(lead)
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

const KAKAO_BACKLOG_MARK: &str = "migration:2026.1022.8.1:kakao-unfiltered";

/// 1022.8 stored and triaged KakaoTalk without omo's prefilter (open-chat noise rooms were never
/// dropped), so its unseen KakaoTalk items are not omo candidates. They are marked seen once,
/// so the action loop does not hand the lead hundreds of noise lines.
pub async fn retire_unfiltered_kakao_backlog(pool: &SqlitePool) -> Result<u64> {
    let done: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM action_loop_seen WHERE item_key = ?")
        .bind(KAKAO_BACKLOG_MARK)
        .fetch_one(pool)
        .await?;
    if done > 0 {
        return Ok(0);
    }
    let stamp = now_rfc3339();
    let retired = sqlx::query(
        "INSERT OR IGNORE INTO action_loop_seen(item_key, seen_at)
         SELECT 'inbox:' || d.item_id, ? FROM inbox_decisions d JOIN inbox_items i ON i.id = d.item_id
         WHERE i.source = 'kakao' AND d.class IN ('bot', 'owner')",
    )
    .bind(&stamp)
    .execute(pool)
    .await?
    .rows_affected();
    sqlx::query("INSERT OR IGNORE INTO action_loop_seen(item_key, seen_at) VALUES(?, ?)")
        .bind(KAKAO_BACKLOG_MARK)
        .bind(&stamp)
        .execute(pool)
        .await?;
    Ok(retired)
}

/// omo-gateway's `scan_unseen_candidates`: triaged `bot` items (never FYI, ignored or
/// untriaged noise; an `owner` item reaches the owner DM once through the owner alert sweep, so
/// it is not also handed to the lead in the home channel) and GitHub items that triage did not
/// take, each once, received within `MAX_ITEM_AGE` of `now`. Mail is never a candidate: mail the
/// owner must act on reaches him through the owner alert sweep, and the rest (CI failure mail,
/// newsletters, receipts) only produced noise in the home channel (2026-10-29: "쓸데없는 메일
/// 알림 하는거 하지마").
async fn unseen_inbox(pool: &SqlitePool, now: DateTime<Utc>) -> Result<Vec<LoopItem>> {
    let oldest = age_cutoff(now);
    #[allow(clippy::type_complexity)]
    let rows: Vec<(String, String, String, String, String, String, String, Option<String>)> = sqlx::query_as(
        "SELECT d.item_id, d.class, COALESCE(d.reason, ''), i.source, COALESCE(i.author, ''), COALESCE(i.title, ''), COALESCE(i.snippet, ''), i.link
         FROM inbox_decisions d
         JOIN inbox_items i ON i.id = d.item_id
         WHERE d.class = 'bot'
           AND i.source <> 'mail'
           AND i.received_at >= ?
           AND NOT EXISTS (SELECT 1 FROM action_loop_seen s WHERE s.item_key = 'inbox:' || d.item_id)
           AND NOT EXISTS (SELECT 1 FROM action_loop_outcomes o WHERE o.item_key = 'inbox:' || d.item_id)
           AND NOT EXISTS (
               SELECT 1 FROM action_proposals p
               WHERE p.origin = 'inbox' AND json_extract(p.payload_json, '$.item_id') = d.item_id
                 AND p.state <> 'auto_allowed'
           )
           AND NOT EXISTS (SELECT 1 FROM action_loop_seen s WHERE s.item_key = 'github:' || d.item_id)
         ORDER BY d.decided_at ASC",
    )
    .bind(&oldest)
    .fetch_all(pool)
    .await?;
    let mut out: Vec<LoopItem> = rows
        .into_iter()
        .map(
            |(id, class, reason, source, author, title, snippet, link)| {
                let text = item_text(&author, &title, &snippet);
                let author = if author.trim().is_empty() {
                    crate::locale::text("보낸 사람 없음", "no sender")
                } else {
                    author.trim().to_owned()
                };
                let line = match readable_reason(&reason) {
                    Some(reason) => format!("{author}: {text} — {reason}"),
                    None => format!("{author}: {text}"),
                };
                LoopItem {
                    item_key: format!("inbox:{id}"),
                    kind: format!("inbox_{class}"),
                    source,
                    line,
                    link,
                    attempts: 1,
                }
            },
        )
        .collect();
    let github: Vec<(String, String, String, Option<String>)> = sqlx::query_as(
        "SELECT i.id, COALESCE(i.author, ''), COALESCE(i.title, ''), i.link FROM inbox_items i
         WHERE i.source = 'github'
           AND i.received_at >= ?
           AND NOT EXISTS (SELECT 1 FROM action_loop_seen s WHERE s.item_key = 'github:' || i.id)
           AND NOT EXISTS (SELECT 1 FROM action_loop_seen s WHERE s.item_key = 'inbox:' || i.id)
           AND NOT EXISTS (SELECT 1 FROM inbox_decisions d WHERE d.item_id = i.id AND d.class IN ('bot', 'owner'))
         ORDER BY i.received_at ASC",
    )
    .bind(&oldest)
    .fetch_all(pool)
    .await?;
    out.extend(
        github
            .into_iter()
            .map(|(id, author, title, link)| LoopItem {
                item_key: format!("github:{id}"),
                kind: "github".into(),
                source: "github".into(),
                line: if author.trim().is_empty() {
                    one_line(&title, 160)
                } else {
                    format!("{}: {}", author.trim(), one_line(&title, 140))
                },
                link,
                attempts: 1,
            }),
    );
    Ok(out)
}

fn one_line(text: &str, max: usize) -> String {
    let flat: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= max {
        flat
    } else {
        let mut cut: String = flat.chars().take(max.saturating_sub(1)).collect();
        cut.push('…');
        cut
    }
}

fn age_cutoff(now: DateTime<Utc>) -> String {
    (now - chrono::Duration::from_std(MAX_ITEM_AGE).unwrap_or_default()).to_rfc3339()
}

fn unanswered_cutoff_ms(now: DateTime<Utc>) -> i64 {
    now.timestamp_millis() - UNANSWERED_AFTER.as_millis() as i64
}

/// Whether `lead` holds an item it got [`UNANSWERED_AFTER`] ago and never closed.
async fn unanswered_due(pool: &SqlitePool, lead: &str, now: DateTime<Utc>) -> Result<bool> {
    Ok(sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM action_loop_outcomes o
                         JOIN lane_events e ON e.id = o.lane_event_id
                        WHERE o.status = 'enqueued' AND o.delivered_at_ms <= ?
                          AND e.lead_session_key = ?)",
    )
    .bind(unanswered_cutoff_ms(now))
    .bind(lead)
    .fetch_one(pool)
    .await?)
}

/// Closes items that ran out of time and returns the ones the lead is to get once more.
async fn requeue_stale(pool: &SqlitePool, now: DateTime<Utc>) -> Result<Vec<LoopItem>> {
    let stamp = now.to_rfc3339();
    sqlx::query(
        "UPDATE action_loop_outcomes SET status = 'failed', detail = 'expired: not handled within 72h', updated_at = ?
         WHERE status = 'enqueued' AND delivered_at_ms IS NULL AND enqueued_at < ?",
    )
    .bind(&stamp)
    .bind(age_cutoff(now))
    .execute(pool)
    .await?;
    let cutoff = unanswered_cutoff_ms(now);
    sqlx::query(
        "UPDATE action_loop_outcomes SET status = 'failed', result = 'unanswered', resolved_at_ms = ?, updated_at = ?
         WHERE status = 'enqueued' AND delivered_at_ms <= ? AND (attempts >= 2 OR source = 'mail')",
    )
    .bind(now.timestamp_millis())
    .bind(&stamp)
    .bind(cutoff)
    .execute(pool)
    .await?;
    let rows: Vec<(String, String, String, String, Option<String>, i64)> = sqlx::query_as(
        "SELECT item_key, kind, source, line, link, attempts FROM action_loop_outcomes
         WHERE status = 'enqueued' AND delivered_at_ms <= ?",
    )
    .bind(cutoff)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(item_key, kind, source, line, link, attempts)| LoopItem {
            item_key,
            kind,
            source,
            line,
            link,
            attempts: attempts + 1,
        })
        .collect())
}

/// Lane-event delivery reasons that hand the event's items over: the lead's turn or the
/// supervisor goal's wake.
pub const DELIVERED_REASONS: [&str; 2] = ["lead_turn", "supervisor_wake"];

/// Records on the open items of `lane_event_ids` that they were handed over at `stamp`. They
/// stay `enqueued` until [`resolve_item`] closes them. Any other reason (`jev_skip`,
/// `duplicate`, `misrouted`, ...) records nothing.
pub async fn mark_delivered(
    pool: &SqlitePool,
    lane_event_ids: &[i64],
    reason: &str,
    stamp: &str,
) -> Result<u64> {
    if !DELIVERED_REASONS.contains(&reason) {
        return Ok(0);
    }
    let mut marked = 0;
    for id in lane_event_ids {
        marked += sqlx::query(
            "UPDATE action_loop_outcomes
             SET delivered_at_ms = CAST(ROUND((julianday(?) - 2440587.5) * 86400000) AS INTEGER),
                 updated_at = ?
             WHERE lane_event_id = ? AND status = 'enqueued'",
        )
        .bind(stamp)
        .bind(stamp)
        .bind(id)
        .execute(pool)
        .await?
        .rows_affected();
    }
    Ok(marked)
}

/// How the lead closed an item.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Resolution {
    /// A goal was opened for it (the goal id).
    Goal(String),
    /// Nothing to do (the reason).
    Dismissed(String),
    /// The lead told the owner itself.
    ToldOwner,
}

/// Closes the open item `item` (the id in the turn text) as `executed`. False when there is no
/// open item of that id.
pub async fn resolve_item(
    pool: &SqlitePool,
    item: &str,
    resolution: Resolution,
    now_ms: i64,
) -> Result<bool> {
    let (result, detail) = match resolution {
        Resolution::Goal(goal) => ("goal", Some(goal)),
        Resolution::Dismissed(reason) => ("dismissed", Some(reason)),
        Resolution::ToldOwner => ("told_owner", None),
    };
    let stamp = DateTime::from_timestamp_millis(now_ms)
        .unwrap_or_default()
        .to_rfc3339();
    let closed = sqlx::query(
        "UPDATE action_loop_outcomes
         SET status = 'executed', result = ?, detail = ?, resolved_at_ms = ?, updated_at = ?
         WHERE item_key = ? AND status = 'enqueued'",
    )
    .bind(result)
    .bind(detail)
    .bind(now_ms)
    .bind(stamp)
    .bind(item)
    .execute(pool)
    .await?;
    Ok(closed.rows_affected() > 0)
}

async fn insert_event(
    pool: &SqlitePool,
    lead: &str,
    kind: &str,
    body: &str,
    release_at: Option<&str>,
) -> Result<i64> {
    let id = sqlx::query(
        "INSERT INTO lane_events(lane_key, lead_session_key, kind, body, created_at, release_at) VALUES(NULL,?,?,?,?,?)",
    )
    .bind(lead)
    .bind(kind)
    .bind(body)
    .bind(now_rfc3339())
    .bind(release_at)
    .execute(pool)
    .await?
    .last_insert_rowid();
    Ok(id)
}

#[derive(Clone, Debug)]
pub struct Readback {
    pub program: String,
}

impl Readback {
    pub fn from_env() -> Self {
        Self {
            program: crate::hub_env::var(CALENDAR_CMD_ENV)
                .ok()
                .map(|value| value.trim().to_owned())
                .filter(|value| !value.is_empty())
                .unwrap_or_else(|| DEFAULT_CALENDAR_CMD.to_owned()),
        }
    }
}

/// `verified` sticks only when `{program} cal get {external_id}` prints the item key.
/// `told_owner` says the outcome claims the owner was told about an inbox item (for example
/// "surfaced to owner"); whatever the status, that claim is refused until the item's owner
/// alert is delivered (sent by the report gate and taken by the transport).
pub async fn record_outcome(
    pool: &SqlitePool,
    item_key: &str,
    status: &str,
    external_id: Option<&str>,
    detail: Option<&str>,
    told_owner: bool,
    readback: &Readback,
) -> Result<()> {
    if !matches!(status, "executed" | "verified" | "failed") {
        return Err(HubError::message(format!(
            "invalid outcome status {status}"
        )));
    }
    let current: Option<(String,)> =
        sqlx::query_as("SELECT status FROM action_loop_outcomes WHERE item_key = ?")
            .bind(item_key)
            .fetch_optional(pool)
            .await?;
    let Some((current_status,)) = current else {
        return Err(HubError::message(format!(
            "unknown action-loop item {item_key}"
        )));
    };
    if current_status == "verified" && status != "verified" {
        return Err(HubError::message(format!(
            "{item_key} is already verified and cannot be overwritten with {status}"
        )));
    }
    if let Some(item_id) = item_key.strip_prefix("inbox:") {
        if told_owner && !crate::owner_alert::delivered(pool, item_id).await? {
            return Err(HubError::message(format!(
                "the gateway has no delivered owner alert for `{item_key}` yet, so this outcome would claim the owner was told when he was not"
            )));
        }
    }
    if status == "executed" {
        if let Some(item_id) = item_key.strip_prefix("inbox:") {
            let kind: Option<String> =
                sqlx::query_scalar("SELECT kind FROM action_loop_outcomes WHERE item_key = ?")
                    .bind(item_key)
                    .fetch_optional(pool)
                    .await?;
            // An owner item closed without an external action claims the owner was told.
            let owner_item = matches!(kind.as_deref(), Some("inbox_owner" | "inbox_urgent"));
            if owner_item
                && external_id.is_none()
                && !crate::owner_alert::delivered(pool, item_id).await?
            {
                return Err(HubError::message(format!(
                    "the gateway has no delivered owner alert for `{item_key}` yet, so this `executed` would claim the owner was told when he was not"
                )));
            }
        }
    }
    let proof = if status == "verified" {
        let id = external_id.ok_or_else(|| HubError::message("verified needs an external id"))?;
        let output = crate::child_env::command(&readback.program)
            .args(["cal", "get", id])
            .output()
            .await
            .map_err(|error| HubError::message(error.to_string()))?;
        if !output.status.success() {
            return Err(HubError::message(format!(
                "calendar readback failed: {}",
                String::from_utf8_lossy(&output.stderr)
            )));
        }
        let text = String::from_utf8_lossy(&output.stdout).into_owned();
        if !text.contains(item_key) {
            return Err(HubError::message(
                "calendar event did not contain the action-loop item key",
            ));
        }
        Some(text)
    } else {
        None
    };
    let stored = proof.or_else(|| detail.map(str::to_owned));
    let changed = sqlx::query(
        "UPDATE action_loop_outcomes
         SET status = ?, external_id = COALESCE(?, external_id), detail = COALESCE(?, detail), updated_at = ?
         WHERE item_key = ? AND (status <> 'verified' OR ? = 'verified')",
    )
    .bind(status)
    .bind(external_id)
    .bind(stored.as_deref())
    .bind(now_rfc3339())
    .bind(item_key)
    .bind(status)
    .execute(pool)
    .await?;
    if changed.rows_affected() == 0 {
        return Err(HubError::message(
            "outcome was verified before this report was written",
        ));
    }
    Ok(())
}

pub const TRIAGE_OPTIONS: &[&str] = &["owner_must_act", "bot_can_handle", "fyi", "ignore"];

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn destructive_proposals_run_only_on_the_owners_approval() {
        // (state, effect, ledger on, allowlisted, yolo, destructive, runs): allowlisted, yolo
        // and auto_allowed never run a destructive action; other actions are unchanged.
        let send = Effect::ExternalSend;
        let unknown = Effect::Unknown;
        let local = Effect::WriteLocal;
        let cases = [
            ("auto_allowed", send, true, false, false, true, false),
            ("auto_allowed", unknown, false, false, false, true, false),
            ("pending", send, true, true, false, true, false),
            ("pending", send, true, false, true, true, false),
            ("approved", send, true, false, false, true, true),
            ("pending", local, true, false, true, false, true),
            ("pending", unknown, true, true, false, false, true),
        ];
        for (state, effect, ledger_on, listed, yolo, destructive, runs) in cases {
            let decided = may_execute(state, effect, false, ledger_on, listed, yolo, destructive);
            assert_eq!(decided, runs, "{state} {effect} {listed} {yolo}");
        }
    }

    #[test]
    fn the_two_flags_default_off() {
        assert!(flag_on(Some("on")));
        assert!(!flag_on(None));
        assert!(!flag_on(Some("0")));
        assert_eq!(COALESCE_WINDOW, Duration::from_secs(120));
        assert_eq!(DEFAULT_DAILY_CAP, 24);
    }

    #[test]
    fn a_kakao_entry_shows_the_message_not_the_room_twice() {
        let item = LoopItem {
            item_key: "inbox:k".into(),
            kind: "inbox_bot".into(),
            source: "kakao".into(),
            line: format!(
                "여신님: {}",
                item_text("여신님", "여신님", "이거 한국어로 번역 가능?")
            ),
            link: None,
            attempts: 1,
        };
        assert_eq!(
            item.format_entry(),
            "[카톡 · 봇 처리] 여신님: 이거 한국어로 번역 가능? [inbox:k]"
        );
        assert_eq!(item_text("X", "New login", "body"), "New login");
        assert_eq!(readable_reason("bot_can_handle"), None);
        assert_eq!(
            readable_reason("인증 코드 도착").as_deref(),
            Some("인증 코드 도착")
        );
    }

    #[tokio::test]
    async fn a_flush_enqueues_once_and_a_read_proposal_runs_when_the_ledger_is_on() {
        let pool = crate::storage::memory().await.unwrap();
        let now = DateTime::parse_from_rfc3339("2026-10-22T03:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        sqlx::query(
            "INSERT INTO inbox_items(id, source, source_ref, snippet, title, received_at, raw_hash, collected_at) VALUES('i1','imessage','m1','ping','Ping',?,'h',?)",
        )
        .bind(now.to_rfc3339())
        .bind(now.to_rfc3339())
        .execute(&pool)
        .await
        .unwrap();
        let loop_ = ActionLoop::new(pool.clone(), "lead").with_cap(24);
        assert!(
            loop_.flush(now).await.unwrap().is_none(),
            "like omo, an untriaged item is not an action-loop candidate"
        );
        sqlx::query("INSERT INTO inbox_items(id, source, source_ref, snippet, title, received_at, raw_hash, collected_at) VALUES('i2','kakao','k2','noise','Room',?,'h2',?)")
            .bind(now.to_rfc3339())
            .bind(now.to_rfc3339())
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO inbox_decisions(item_id, class, reason, status, decided_at) VALUES('i2','fyi','fyi','open',?)")
            .bind(now.to_rfc3339())
            .execute(&pool)
            .await
            .unwrap();
        assert!(
            loop_.flush(now).await.unwrap().is_none(),
            "FYI items stay out"
        );
        sqlx::query("INSERT INTO inbox_decisions(item_id, class, reason, status, decided_at) VALUES('i1','bot','bot can reply','open',?)")
            .bind(now.to_rfc3339())
            .execute(&pool)
            .await
            .unwrap();
        let event = loop_.flush(now).await.unwrap();
        assert!(event.is_some());
        let body: String =
            sqlx::query_scalar("SELECT body FROM lane_events WHERE kind = 'action_loop'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert!(
            body.starts_with("[문자 · 봇 처리] 보낸 사람 없음: Ping"),
            "{body}"
        );
        assert!(loop_.flush(now).await.unwrap().is_none());
        let status: String = sqlx::query_scalar(
            "SELECT status FROM action_loop_outcomes WHERE item_key = 'inbox:i1'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(status, "enqueued");
        sqlx::query(
            "INSERT INTO action_proposals(origin, session_key, signature, effect, summary, payload_json, state) VALUES('loop','s','read:printf:','read','printf hi',?, 'pending')",
        )
        .bind(json!({"command": "printf hi"}).to_string())
        .execute(&pool)
        .await
        .unwrap();
        assert_eq!(loop_.execute_ready(false).await.unwrap(), 0);
        assert_eq!(loop_.execute_ready(true).await.unwrap(), 1);
        let detail: String = sqlx::query_scalar(
            "SELECT detail FROM action_loop_outcomes WHERE item_key = 'proposal:1'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(detail, "hi");
        let report: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM lane_events WHERE kind = 'action_report'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(report, 1);
    }

    #[tokio::test]
    async fn spend_stays_pending_and_verified_needs_the_calendar_readback() {
        let pool = crate::storage::memory().await.unwrap();
        let loop_ = ActionLoop::new(pool.clone(), "lead");
        sqlx::query(
            "INSERT INTO action_proposals(origin, session_key, signature, effect, summary, payload_json, state) VALUES('loop','s','spend','spend','stripe',?, 'pending')",
        )
        .bind(json!({"command": "stripe charges create --amount 1000"}).to_string())
        .execute(&pool)
        .await
        .unwrap();
        assert_eq!(loop_.execute_ready(true).await.unwrap(), 0);
        sqlx::query(
            "INSERT INTO action_loop_outcomes(item_key, kind, source, line, status, attempts, enqueued_at, updated_at) VALUES('inbox:i9','inbox','mail','ping','enqueued',1,?,?)",
        )
        .bind(now_rfc3339())
        .bind(now_rfc3339())
        .execute(&pool)
        .await
        .unwrap();
        let missing = record_outcome(
            &pool,
            "inbox:i9",
            "verified",
            Some("evt"),
            None,
            false,
            &Readback {
                program: "false".into(),
            },
        )
        .await;
        assert!(missing.is_err());
        let (suffix, body) = if cfg!(windows) {
            (".cmd", "@echo off\r\necho %~3\r\n")
        } else {
            ("", "#!/bin/sh\nprintf '%s\\n' \"$3\"\n")
        };
        let script =
            std::env::temp_dir().join(format!("ferryx-cal-{}{suffix}", std::process::id()));
        std::fs::write(&script, body).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(&script).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&script, perms).unwrap();
        }
        record_outcome(
            &pool,
            "inbox:i9",
            "verified",
            Some("inbox:i9"),
            None,
            false,
            &Readback {
                program: script.to_string_lossy().into_owned(),
            },
        )
        .await
        .unwrap();
        let status: String = sqlx::query_scalar(
            "SELECT status FROM action_loop_outcomes WHERE item_key = 'inbox:i9'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(status, "verified");
        let _ = std::fs::remove_file(script);
    }

    #[test]
    fn quiet_hours_are_before_0800_kst() {
        let quiet = DateTime::parse_from_rfc3339("2026-10-21T22:30:00Z")
            .unwrap()
            .with_timezone(&Utc);
        assert!(in_quiet_hours(quiet));
        assert_eq!(
            next_0800(quiet),
            DateTime::parse_from_rfc3339("2026-10-21T23:00:00Z")
                .unwrap()
                .with_timezone(&Utc)
        );
        let day = DateTime::parse_from_rfc3339("2026-10-22T03:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        assert!(!in_quiet_hours(day));
        // An English/UTC owner's quiet hours and labels follow his locale.
        crate::locale::with(crate::locale::OwnerLocale::english_utc(), || {
            assert!(!in_quiet_hours(quiet), "22:30 UTC is not before 08:00 UTC");
            assert_eq!(
                next_0800(quiet),
                DateTime::parse_from_rfc3339("2026-10-22T08:00:00Z")
                    .unwrap()
                    .with_timezone(&Utc)
            );
            let item = LoopItem {
                item_key: "inbox:k".into(),
                kind: "inbox_owner".into(),
                source: "kakao".into(),
                line: "Ann: lunch?".into(),
                link: None,
                attempts: 1,
            };
            assert_eq!(
                item.format_entry(),
                "[KakaoTalk · Needs you] Ann: lunch? [inbox:k]"
            );
        });
    }

    #[tokio::test]
    async fn a_foreign_lead_keeps_the_item_and_quiet_hours_hold_delivery() {
        let pool = crate::storage::memory().await.unwrap();
        let quiet = DateTime::parse_from_rfc3339("2026-10-21T22:30:00Z")
            .unwrap()
            .with_timezone(&Utc);
        sqlx::query(
            "INSERT INTO inbox_items(id, source, source_ref, snippet, title, received_at, raw_hash, collected_at) VALUES('i1','imessage','m1','ping','Ping',?,'h',?)",
        )
        .bind(quiet.to_rfc3339())
        .bind(quiet.to_rfc3339())
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO inbox_decisions(item_id, class, reason, status, decided_at) VALUES('i1','bot','bot can reply','open',?)",
        )
        .bind(quiet.to_rfc3339())
        .execute(&pool)
        .await
        .unwrap();
        let first = ActionLoop::new(pool.clone(), "lead-a").with_cap(24);
        assert!(first.flush(quiet).await.unwrap().is_some());
        let kind: String =
            sqlx::query_scalar("SELECT kind FROM action_loop_outcomes WHERE item_key = 'inbox:i1'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(kind, "inbox_bot");
        let release: String =
            sqlx::query_scalar("SELECT release_at FROM lane_events WHERE kind = 'action_loop'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(release, next_0800(quiet).to_rfc3339());
        sqlx::query("DELETE FROM action_loop_seen")
            .execute(&pool)
            .await
            .unwrap();
        let second = ActionLoop::new(pool.clone(), "lead-b").with_cap(24);
        assert!(second.flush(quiet).await.unwrap().is_none());
        let events: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM lane_events WHERE kind = 'action_loop'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(events, 1);
        // A row an earlier build enqueued for an owner item still needs a delivered alert.
        sqlx::query(
            "UPDATE action_loop_outcomes SET kind = 'inbox_owner' WHERE item_key = 'inbox:i1'",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query("DELETE FROM delivery_obligations")
            .execute(&pool)
            .await
            .unwrap();
        let refused = record_outcome(
            &pool,
            "inbox:i1",
            "executed",
            None,
            Some("surfaced"),
            true,
            &Readback::from_env(),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(refused.contains("no delivered owner alert"));
        sqlx::query(
            "INSERT INTO delivery_obligations(id, state, body, updated_at) VALUES('obl:owner-alert:i1','delivered','told',?)",
        )
        .bind(quiet.to_rfc3339())
        .execute(&pool)
        .await
        .unwrap();
        record_outcome(
            &pool,
            "inbox:i1",
            "executed",
            None,
            Some("surfaced"),
            true,
            &Readback::from_env(),
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn items_older_than_72h_are_not_enqueued_and_old_enqueued_rows_expire() {
        let pool = crate::storage::memory().await.unwrap();
        let now = Utc::now();
        let old = (now - chrono::Duration::hours(80)).to_rfc3339();
        let fresh = (now - chrono::Duration::hours(1)).to_rfc3339();
        for (id, at) in [("old", &old), ("new", &fresh)] {
            sqlx::query("INSERT INTO inbox_items(id, source, source_ref, snippet, received_at, raw_hash, collected_at) VALUES(?,'imessage',?,'x',?,'h',?)")
                .bind(id).bind(id).bind(at).bind(at)
                .execute(&pool).await.unwrap();
            sqlx::query("INSERT INTO inbox_decisions(item_id, class, reason, status, decided_at) VALUES(?, 'bot', 'r', 'open', ?)")
                .bind(id).bind(at)
                .execute(&pool).await.unwrap();
        }
        let keys: Vec<String> = unseen_inbox(&pool, now)
            .await
            .unwrap()
            .into_iter()
            .map(|item| item.item_key)
            .collect();
        assert_eq!(keys, vec!["inbox:new".to_owned()]);
        sqlx::query("INSERT INTO action_loop_outcomes(item_key, kind, source, line, status, attempts, enqueued_at, updated_at) VALUES('inbox:stale','inbox','mail','l','enqueued',1,?,?)")
            .bind(&old).bind(&old)
            .execute(&pool).await.unwrap();
        assert!(requeue_stale(&pool, now).await.unwrap().is_empty());
        let status: String = sqlx::query_scalar(
            "SELECT status FROM action_loop_outcomes WHERE item_key = 'inbox:stale'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(status, "failed");
    }

    #[tokio::test]
    async fn an_ignored_item_is_given_once_more_then_closed_unanswered() {
        let pool = crate::storage::memory().await.unwrap();
        let now = DateTime::parse_from_rfc3339("2026-10-22T03:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        sqlx::query("INSERT INTO inbox_items(id, source, source_ref, snippet, received_at, raw_hash, collected_at) VALUES('i1','imessage','m1','ping',?,'h',?)")
            .bind(now.to_rfc3339())
            .bind(now.to_rfc3339())
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO inbox_decisions(item_id, class, reason, status, decided_at) VALUES('i1','bot','r','open',?)")
            .bind(now.to_rfc3339())
            .execute(&pool)
            .await
            .unwrap();
        let loop_ = ActionLoop::new(pool.clone(), "lead").with_cap(24);
        let first = loop_.flush(now).await.unwrap().expect("listed");
        mark_delivered(&pool, &[first], "lead_turn", &now.to_rfc3339())
            .await
            .unwrap();
        let soon = now + chrono::Duration::hours(23);
        assert!(loop_.flush(soon).await.unwrap().is_none());
        let later = now + chrono::Duration::hours(25);
        let second = loop_.flush(later).await.unwrap().expect("given once more");
        mark_delivered(&pool, &[second], "lead_turn", &later.to_rfc3339())
            .await
            .unwrap();
        let last = later + chrono::Duration::hours(25);
        assert!(loop_.flush(last).await.unwrap().is_none());
        let row: (String, Option<String>, i64) = sqlx::query_as(
            "SELECT status, result, attempts FROM action_loop_outcomes WHERE item_key = 'inbox:i1'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(row, ("failed".into(), Some("unanswered".into()), 2));
        let closed = resolve_item(
            &pool,
            "inbox:i1",
            Resolution::Dismissed("late".into()),
            last.timestamp_millis(),
        )
        .await
        .unwrap();
        assert!(!closed);
    }

    /// 2026-10-28: owner items rode the action loop into a lead turn in the home channel while
    /// the alert sweep also posted them to the owner DM. They now reach the owner DM only.
    #[tokio::test]
    async fn an_owner_item_goes_to_the_owner_dm_once_and_not_to_the_lead() {
        let pool = crate::storage::memory().await.unwrap();
        let now = Utc::now();
        for (id, class, source) in [("own", "owner", "mail"), ("bot", "bot", "imessage")] {
            // The mail alert is classified by its text: keep it account-critical so this test
            // asserts the owner DM, not the low-value digest.
            sqlx::query(
                "INSERT INTO inbox_items(id, source, source_ref, author, title, snippet, received_at, raw_hash, collected_at)
                 VALUES(?,?,?,'Ada',?,'security alert',?,'h',?)",
            )
                .bind(id).bind(source).bind(id).bind(id).bind(now.to_rfc3339()).bind(now.to_rfc3339())
                .execute(&pool).await.unwrap();
            sqlx::query("INSERT INTO inbox_decisions(item_id, class, reason, status, decided_at) VALUES(?, ?, 'r', 'open', ?)")
                .bind(id).bind(class).bind(now.to_rfc3339())
                .execute(&pool).await.unwrap();
        }
        let mut loop_ = ActionLoop::new(pool.clone(), "lead").with_cap(24);
        loop_.owner_session_key = Some("owner-dm".into());
        assert!(loop_.flush(now).await.unwrap().is_some());
        assert!(loop_.flush(now).await.unwrap().is_none());
        let body: String =
            sqlx::query_scalar("SELECT body FROM lane_events WHERE kind = 'action_loop'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert!(body.contains("bot"), "{body}");
        assert!(
            !body.contains("inbox:own"),
            "an owner item is not handed to the lead: {body}"
        );
        let posted: Vec<(String, String)> =
            sqlx::query_as("SELECT session_key, text FROM chat_outbox")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert_eq!(posted.len(), 1, "{posted:?}");
        assert_eq!(posted[0].0, "owner-dm");
        assert!(posted[0].1.contains("own"), "{posted:?}");
    }

    #[tokio::test]
    async fn the_unfiltered_kakao_backlog_is_retired_once() {
        let pool = crate::storage::memory().await.unwrap();
        let now = Utc::now().to_rfc3339();
        for (id, source) in [("k1", "kakao"), ("m1", "imessage")] {
            sqlx::query("INSERT INTO inbox_items(id, source, source_ref, snippet, received_at, raw_hash, collected_at) VALUES(?,?,?,'x',?,'h',?)")
                .bind(id).bind(source).bind(id).bind(&now).bind(&now)
                .execute(&pool).await.unwrap();
            sqlx::query("INSERT INTO inbox_decisions(item_id, class, reason, status, decided_at) VALUES(?, 'bot', 'r', 'open', ?)")
                .bind(id).bind(&now)
                .execute(&pool).await.unwrap();
        }
        assert_eq!(retire_unfiltered_kakao_backlog(&pool).await.unwrap(), 1);
        assert_eq!(retire_unfiltered_kakao_backlog(&pool).await.unwrap(), 0);
        let keys: Vec<String> = unseen_inbox(&pool, Utc::now())
            .await
            .unwrap()
            .into_iter()
            .map(|item| item.item_key)
            .collect();
        assert_eq!(keys, vec!["inbox:m1".to_owned()]);
    }

    /// 2026-10-29 "쓸데없는 메일 알림 하는거 하지마": CI failure mail and other bot-class mail no
    /// longer reach the lead, and mail an earlier build enqueued is not handed back every 30 min.
    #[tokio::test]
    async fn bot_class_mail_never_reaches_the_lead() {
        let pool = crate::storage::memory().await.unwrap();
        let now = Utc::now();
        let at = now.to_rfc3339();
        sqlx::query("INSERT INTO inbox_items(id, source, source_ref, author, title, snippet, received_at, raw_hash, collected_at) VALUES('ci','mail','ci','Indo <notifications@github.com>','[Indosaram/ferryx] Run failed: clippy-lane','x',?,'h',?)")
            .bind(&at).bind(&at)
            .execute(&pool).await.unwrap();
        sqlx::query("INSERT INTO inbox_decisions(item_id, class, reason, status, decided_at) VALUES('ci', 'bot', 'r', 'open', ?)")
            .bind(&at)
            .execute(&pool).await.unwrap();
        let loop_ = ActionLoop::new(pool.clone(), "lead").with_cap(24);
        assert!(loop_.flush(now).await.unwrap().is_none());
        let older = (now - chrono::Duration::hours(2)).to_rfc3339();
        sqlx::query("INSERT INTO action_loop_outcomes(item_key, kind, source, line, status, attempts, enqueued_at, updated_at) VALUES('inbox:old','inbox_bot','mail','l','enqueued',1,?,?)")
            .bind(&older).bind(&older)
            .execute(&pool).await.unwrap();
        assert!(requeue_stale(&pool, now).await.unwrap().is_empty());
        let events: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM lane_events WHERE kind = 'action_loop'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(events, 0);
    }
}
