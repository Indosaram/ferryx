//! Owner alerts that do not depend on an agent turn.
//! A triage verdict that needs the owner is one plain line, recorded as a delivery obligation.
use crate::chat::adapter::{adapter_for, adapters, default_home, imported_home};
use chrono::{DateTime, Duration, Utc};
use sqlx::SqlitePool;

use crate::error::Result;
use crate::storage::WriteTx;

pub const OBLIGATION_PREFIX: &str = "obl:owner-alert:";
/// Exclusive upper bound matching [`OBLIGATION_PREFIX`] (`':'` + 1 == `';'`) for B-tree range seeks.
const OBLIGATION_PREFIX_END: &str = "obl:owner-alert;";
/// Retry window: older undelivered owner alerts are cancelled and explicitly suppressed.
pub const MAX_ALERT_AGE_HOURS: i64 = 24;
pub const MAX_ALERTS_PER_SWEEP: i64 = 10;
/// While the alert of a conversation was queued less than this long ago and the owner has not
/// answered that conversation, a new message of it is added to that alert instead of being
/// posted as an alert of its own.
pub const COALESCE_WINDOW_MINUTES: i64 = 30;
/// A coalesced alert stops growing at this many lines; the next message starts a new alert.
pub const MAX_COALESCED_LINES: usize = 12;
/// A KakaoTalk owner item waits this long after it arrived before it is alerted, so a message
/// the owner reads in the app meanwhile goes to the digest instead ([`alert_salience`]).
pub const KAKAO_HOLD_MINUTES: i64 = 15;

#[derive(Debug, Clone, Default, PartialEq, Eq, sqlx::FromRow)]
pub struct PendingAlert {
    pub item_id: String,
    pub source: String,
    /// The item's id at its source; for KakaoTalk the message log id.
    pub source_ref: String,
    pub author: Option<String>,
    pub title: Option<String>,
    pub snippet: String,
    pub link: Option<String>,
    /// KakaoTalk room type (`DirectChat`, `MultiChat`, `OM`, ...) the item was collected from.
    pub room_type: Option<String>,
    /// The room's last read message id as PirateTalk last reported it (`kakao_room_reads`).
    pub last_read_log_id: Option<String>,
    /// Triage marked the item due today or about money ([`crate::inbox::is_urgent`]): it is an
    /// action whatever its source rules say, and a KakaoTalk one is not held back.
    #[sqlx(default)]
    pub urgent: bool,
}

pub fn source_label(source: &str) -> &str {
    let locale = crate::locale::current();
    if let Some(adapter) = adapter_for(source) {
        let (korean, english) = adapter.label();
        return locale.pick(korean, english);
    }
    match source {
        "mail" => locale.pick("메일", "Mail"),
        "kakao" => locale.pick("카톡", "KakaoTalk"),
        "imessage" => locale.pick("문자", "SMS"),
        "github" => "GitHub",
        "cron" => locale.pick("크론", "Cron"),
        other => other,
    }
}

/// Sources whose `title` is the room or chat name, not a subject: the message is the snippet.
fn is_chat(source: &str) -> bool {
    matches!(source, "kakao" | "imessage") || adapter_for(source).is_some()
}

/// The inbox sources alerts are made of, as an SQL list: the collectors and every messenger's
/// id (compile-time constants).
fn alert_sources() -> String {
    ["mail", "kakao", "imessage", "github", "cron"]
        .into_iter()
        .chain(adapters().iter().map(|adapter| adapter.id()))
        .map(|source| format!("'{source}'"))
        .collect::<Vec<_>>()
        .join(",")
}

/// Words a chat app puts in place of a message it cannot show as text (photo, sticker, file).
const PLACEHOLDER_WORDS: &[&str] = &[
    "사진",
    "이미지",
    "동영상",
    "파일",
    "이모티콘",
    "스티커",
    "photo",
    "image",
    "video",
    "file",
    "sticker",
    "emoticon",
];

/// True when no readable text is left: links and images only, or placeholder words only.
fn is_placeholder(text: &str) -> bool {
    crate::report_gate::is_empty_body(text)
        || text.split_whitespace().all(|word| {
            let word = word
                .trim_matches(|c: char| !c.is_alphanumeric())
                .to_lowercase();
            word.is_empty() || PLACEHOLDER_WORDS.contains(&word.as_str())
        })
}

/// What the alert relays: for a chat the message itself (its title is the room), for mail,
/// GitHub and cron the subject, else the body. Empty when nothing readable is left: a bare
/// image or sticker, or a field that only repeats the sender's name.
fn alert_content(alert: &PendingAlert) -> String {
    let author = alert.author.as_deref().map(str::trim).unwrap_or("");
    let readable = |text: &str| {
        let text = text.trim();
        (!text.is_empty() && text != author && !is_placeholder(text)).then(|| text.to_owned())
    };
    let subject = if is_chat(&alert.source) {
        None
    } else {
        alert.title.as_deref().and_then(readable)
    };
    subject
        .or_else(|| readable(alert.snippet.as_str()))
        .unwrap_or_default()
}

/// Who the alert is from: the sender, after the room name when the chat room is not just the
/// sender's own name.
fn alert_who(alert: &PendingAlert) -> String {
    let author = alert
        .author
        .as_deref()
        .map(str::trim)
        .filter(|author| !author.is_empty());
    let room = alert
        .title
        .as_deref()
        .map(str::trim)
        .filter(|room| is_chat(&alert.source) && !room.is_empty() && Some(*room) != author);
    match (room, author) {
        (Some(room), Some(author)) => format!("{} · {}", one_line(room, 40), one_line(author, 40)),
        (Some(room), None) => one_line(room, 60),
        (None, Some(author)) => one_line(author, 60),
        (None, None) => crate::locale::text("알 수 없음", "unknown"),
    }
}

/// One alert line: source, sender and the message. Never the sender's name twice.
pub fn alert_line(alert: &PendingAlert) -> String {
    let label = source_label(&alert.source);
    let who = alert_who(alert);
    let what = one_line(&alert_content(alert), 200);
    let mut line = if what.is_empty() {
        format!("📬 [{label}] {who}")
    } else {
        format!("📬 [{label}] {who} — {what}")
    };
    if let Some(link) = alert.link.as_deref().filter(|link| !link.trim().is_empty()) {
        line.push_str(&format!("\n{link}"));
    }
    line
}

/// The alert line of an inbox item while the owner has not settled it; None once he answered,
/// dismissed or finished it.
pub async fn open_alert_line(
    conn: &mut sqlx::SqliteConnection,
    item_id: &str,
) -> Result<Option<String>> {
    let alert: Option<PendingAlert> = sqlx::query_as(
        "SELECT i.id AS item_id, i.source, i.source_ref, i.author, i.title, i.snippet, i.link, i.room_type,
                r.last_read_log_id
           FROM inbox_items i
           JOIN inbox_decisions d ON d.item_id = i.id
           LEFT JOIN kakao_room_reads r ON i.source = 'kakao' AND r.room_id = i.thread_ref
          WHERE i.id = ? AND d.status = 'open'",
    )
    .bind(item_id)
    .fetch_optional(conn)
    .await?;
    Ok(alert.map(|alert| alert_line(&alert)))
}

/// A later message of a conversation, as a line added under the conversation's alert. The
/// sender is named only when it is not the sender the alert was first about.
fn continuation_line(alert: &PendingAlert, first_sender: Option<&str>) -> String {
    let what = one_line(&alert_content(alert), 200);
    match alert
        .author
        .as_deref()
        .map(str::trim)
        .filter(|author| !author.is_empty())
    {
        Some(author) if Some(author) != first_sender.map(str::trim) => {
            format!("↳ {}: {what}", one_line(author, 40))
        }
        _ => format!("↳ {what}"),
    }
}

/// The alert line with the mail brief, when there is one, as two short lines under the subject:
/// what the mail says, and what the sender asks for. A brief with no ask adds only the summary.
pub fn alert_text(alert: &PendingAlert, brief: Option<&crate::mail_brief::Brief>) -> String {
    let mut text = alert_line(alert);
    if let Some(brief) = brief {
        let locale = crate::locale::current();
        text.push_str(&format!(
            "\n{} {}",
            locale.pick("내용:", "Summary:"),
            one_line(&brief.summary, 300)
        ));
        if let Some(action) = &brief.action {
            text.push_str(&format!(
                "\n{} {}",
                locale.pick("요청:", "Asks:"),
                one_line(action, 160)
            ));
        }
    }
    text
}

pub fn one_line(text: &str, max_chars: usize) -> String {
    let flat: String = text
        .chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect();
    let flat = flat.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= max_chars {
        return flat;
    }
    let mut cut: String = flat.chars().take(max_chars).collect();
    cut.push('…');
    cut
}

/// The open owner items not alerted yet, urgent ones first. A KakaoTalk item is held until
/// [`KAKAO_HOLD_MINUTES`] after it arrived, so its read check runs at send time; an urgent one
/// is not held.
pub async fn pending_alerts(pool: &SqlitePool, now: DateTime<Utc>) -> Result<Vec<PendingAlert>> {
    let since = (now - Duration::hours(MAX_ALERT_AGE_HOURS)).to_rfc3339();
    let held_since = (now - Duration::minutes(KAKAO_HOLD_MINUTES)).to_rfc3339();
    let rows = sqlx::query_as::<_, PendingAlert>(&format!(
        "SELECT i.id AS item_id, i.source, i.source_ref, i.author, i.title, i.snippet, i.link, i.room_type,
                r.last_read_log_id, d.urgent
           FROM inbox_decisions d
           JOIN inbox_items i ON i.id = d.item_id
           LEFT JOIN kakao_room_reads r ON i.source = 'kakao' AND r.room_id = i.thread_ref
          WHERE d.class = 'owner'
            AND d.status = 'open'
            AND i.source IN ({sources})
            AND julianday(d.decided_at) >= julianday(?)
            AND (i.source != 'kakao' OR d.urgent = 1 OR julianday(i.received_at) <= julianday(?))
            -- Earlier builds surfaced these through the action loop; do not repeat them.
            AND NOT EXISTS (SELECT 1 FROM action_loop_outcomes a WHERE a.item_key = 'inbox:' || i.id)
            AND NOT EXISTS (
                SELECT 1 FROM delivery_obligations o
                 WHERE o.id = ? || i.id
                   AND o.state IN ('pending', 'attempting', 'delivered', 'suppressed')
            )
          ORDER BY d.urgent DESC, d.decided_at ASC
          LIMIT ?",
        sources = alert_sources()
    ))
    .bind(since)
    .bind(held_since)
    .bind(OBLIGATION_PREFIX)
    .bind(MAX_ALERTS_PER_SWEEP)
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

/// The owner items [`pending_alerts`] would surface, but whose notice is already queued and not
/// yet delivered: the candidates of [`reissue`] when their body or verdict changed.
async fn reissuable_alerts(pool: &SqlitePool, now: DateTime<Utc>) -> Result<Vec<PendingAlert>> {
    let since = (now - Duration::hours(MAX_ALERT_AGE_HOURS)).to_rfc3339();
    let rows = sqlx::query_as::<_, PendingAlert>(&format!(
        "SELECT i.id AS item_id, i.source, i.source_ref, i.author, i.title, i.snippet, i.link, i.room_type,
                r.last_read_log_id, d.urgent
           FROM inbox_decisions d
           JOIN inbox_items i ON i.id = d.item_id
           JOIN delivery_obligations o ON o.id = ? || i.id AND o.state = 'pending'
           LEFT JOIN kakao_room_reads r ON i.source = 'kakao' AND r.room_id = i.thread_ref
          WHERE d.class = 'owner'
            AND d.status = 'open'
            AND i.source IN ({sources})
            AND julianday(d.decided_at) >= julianday(?)
            AND NOT EXISTS (SELECT 1 FROM action_loop_outcomes a WHERE a.item_key = 'inbox:' || i.id)
          ORDER BY d.decided_at ASC
          LIMIT ?",
        sources = alert_sources()
    ))
    .bind(OBLIGATION_PREFIX)
    .bind(since)
    .bind(MAX_ALERTS_PER_SWEEP)
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

/// How much one owner item needs the owner. No model is asked; the rules are:
/// - an urgent item (due today, or about a deadline or payment) is `Action` from any source,
///   KakaoTalk group chats included, unless it is a KakaoTalk message the owner already read in
///   the app;
/// - mail is `Action` only when it is an account/security/billing notice
///   ([`crate::inbox_prefilter::is_account_critical`]) or its brief names an ask; other mail goes
///   to the daily digest as `Fyi`, still with its brief;
/// - KakaoTalk is `Action` for a direct chat, and for a group chat (`MultiChat`) only when the
///   message names the owner (`owner_kakao_name` / `owner_kakao_authors`); any other or unknown
///   room type is `Fyi`. A message the owner already read in the app (its id at or below the
///   room's last read id) is `Fyi`; an unreadable id never makes it `Fyi`;
/// - every other source (iMessage, Slack, Discord, Telegram, GitHub, cron) is `Action`.
pub fn alert_salience(
    alert: &PendingAlert,
    brief: Option<&crate::mail_brief::Brief>,
    rules: &crate::inbox_prefilter::PrefilterRules,
) -> crate::report_gate::Salience {
    use crate::report_gate::Salience;
    if alert.urgent && !(alert.source == "kakao" && read_in_app(alert)) {
        return Salience::Action;
    }
    match alert.source.as_str() {
        "mail" => {}
        "kakao" => {
            let needs_owner = match alert.room_type.as_deref() {
                Some("DirectChat") => true,
                Some("MultiChat") => names_owner(&alert.snippet, rules),
                _ => false,
            };
            return if needs_owner && !read_in_app(alert) {
                Salience::Action
            } else {
                Salience::Fyi
            };
        }
        _ => return Salience::Action,
    }
    let text = [
        alert.author.as_deref().unwrap_or_default(),
        alert.title.as_deref().unwrap_or_default(),
        alert.snippet.as_str(),
    ]
    .join(" ")
    .to_lowercase();
    let actionable = brief.is_some_and(|brief| brief.action.is_some());
    if actionable || crate::inbox_prefilter::is_account_critical(&text) {
        Salience::Action
    } else {
        Salience::Fyi
    }
}

/// True when a KakaoTalk message mentions one of the owner's names.
/// An ASCII name must stand as a word ("indo" is not in "window"); a Korean name is matched
/// anywhere, since a particle or honorific attaches to it ("윤인도님").
fn names_owner(snippet: &str, rules: &crate::inbox_prefilter::PrefilterRules) -> bool {
    let snippet = snippet.to_lowercase();
    std::iter::once(&rules.owner_kakao_name)
        .chain(&rules.owner_kakao_authors)
        .map(|name| name.trim().to_lowercase())
        .filter(|name| !name.is_empty())
        .any(|name| {
            if !name.is_ascii() {
                return snippet.contains(&name);
            }
            snippet.match_indices(&name).any(|(at, _)| {
                let word =
                    |ch: Option<char>| ch.is_some_and(|ch| ch.is_ascii_alphanumeric() || ch == '_');
                !word(snippet[..at].chars().next_back())
                    && !word(snippet[at + name.len()..].chars().next())
            })
        })
}

/// True when the owner already read this KakaoTalk message: its log id is at or below its room's
/// last read log id, both read as unsigned integers. False when either is missing or unreadable.
fn read_in_app(alert: &PendingAlert) -> bool {
    let id = |text: &str| text.trim().parse::<u64>().ok();
    match (
        id(&alert.source_ref),
        alert.last_read_log_id.as_deref().and_then(id),
    ) {
        (Some(message), Some(read)) => message <= read,
        _ => false,
    }
}

/// The gate report for one pending owner item. Its topic is the obligation identity (the
/// item), never the wording, so a re-worded alert about the same item is a duplicate.
/// Its quote is the subject owner rules match (the title, or the message when the title only
/// repeats the sender), and empty when the message has nothing readable ([`alert_content`]),
/// so the gate drops such an alert (`Empty`) and the conversation's next alert carries on.
pub fn alert_report(
    alert: &PendingAlert,
    brief: Option<&crate::mail_brief::Brief>,
    rules: &crate::inbox_prefilter::PrefilterRules,
) -> crate::report_gate::Report {
    let label = source_label(&alert.source);
    let author = alert.author.as_deref().map(str::trim);
    let quote = if alert_content(alert).is_empty() {
        String::new()
    } else {
        alert
            .title
            .as_deref()
            .map(str::trim)
            .filter(|title| !title.is_empty() && Some(*title) != author)
            .unwrap_or(alert.snippet.trim())
            .to_owned()
    };
    crate::report_gate::Report::new(
        format!("{OBLIGATION_PREFIX}{}", alert.item_id),
        alert.source.clone(),
        format!("inbox:{}", alert.item_id),
        alert_salience(alert, brief, rules),
        crate::locale::current().pick(
            &format!("확인이 필요한 {label} 연락"),
            &format!("A {label} message that needs you"),
        ),
    )
    .with_state(&format!("open:{}", alert.item_id))
    .with_quote(quote)
    .with_sender(alert.author.clone().unwrap_or_default())
    .with_origin(alert.item_id.clone())
}

/// Writes one obligation per pending owner item. Each item goes through the report gate; the
/// ones it holds back are recorded `suppressed` so a later sweep does not resubmit them. A sent
/// item is its own outbox line and Slack message, unless its conversation has a recent
/// unanswered alert ([`coalesce_target`]): then it is added to that alert. No sweep repeats one.
pub async fn sweep(pool: &SqlitePool, owner_session: &str, now: DateTime<Utc>) -> Result<usize> {
    let alerts = pending_alerts(pool, now).await?;
    if alerts.is_empty() {
        return Ok(0);
    }
    let rules = crate::inbox_prefilter::PrefilterRules::from_home();
    sweep_alerts(pool, owner_session, now, &alerts, &rules).await
}

/// [`sweep`] under the given owner rules instead of the ones in `HOME`.
#[cfg(any(test, feature = "test-support"))]
pub async fn sweep_with(
    pool: &SqlitePool,
    owner_session: &str,
    now: DateTime<Utc>,
    rules: &crate::inbox_prefilter::PrefilterRules,
) -> Result<usize> {
    let alerts = pending_alerts(pool, now).await?;
    sweep_alerts(pool, owner_session, now, &alerts, rules).await
}

async fn sweep_alerts(
    pool: &SqlitePool,
    owner_session: &str,
    now: DateTime<Utc>,
    alerts: &[PendingAlert],
    rules: &crate::inbox_prefilter::PrefilterRules,
) -> Result<usize> {
    for alert in alerts {
        let brief = if alert.source == "mail" {
            crate::mail_brief::for_item(&alert.item_id).await
        } else {
            None
        };
        let report = alert_report(alert, brief.as_ref(), rules);
        let obligation = format!("{OBLIGATION_PREFIX}{}", alert.item_id);
        // An item the gate sends to the digest is one line there, never an addition to an
        // unanswered alert of the same conversation.
        let anchor = if report.salience == crate::report_gate::Salience::Fyi {
            None
        } else {
            coalesce_target(pool, owner_session, alert, now).await?
        };
        if let Some(anchor) = anchor {
            let absorbed = coalesce(pool, &anchor, alert, &report, &obligation).await?;
            if absorbed {
                continue;
            }
        }
        let text = alert_text(alert, brief.as_ref());
        let (_, outbox_id) = crate::report_gate::queue_delivery(
            pool,
            owner_session,
            &report,
            false,
            &text,
            Some(&obligation),
        )
        .await?;
        if let Some(outbox_id) = outbox_id {
            post_queued(pool, outbox_id, owner_session, &text).await?;
        }
    }
    Ok(alerts.len())
}

/// The alert a new message of a conversation is added to.
struct Anchor {
    outbox_id: i64,
    session: String,
    platform: String,
    text: String,
    channel: Option<String>,
    ts: Option<String>,
    delivered: bool,
    first_sender: Option<String>,
}

type AnchorRow = (
    i64,
    String,
    String,
    String,
    Option<String>,
    Option<String>,
    bool,
    Option<String>,
);

/// The owner alert of the same conversation (source and thread) queued for this owner session
/// less than [`COALESCE_WINDOW_MINUTES`] ago, while none of the items it carries was settled
/// (the owner answered in the room, or approved it) and it has room for another line.
async fn coalesce_target(
    pool: &SqlitePool,
    owner_session: &str,
    alert: &PendingAlert,
    now: DateTime<Utc>,
) -> Result<Option<Anchor>> {
    let thread: Option<String> =
        sqlx::query_scalar("SELECT thread_ref FROM inbox_items WHERE id = ?")
            .bind(&alert.item_id)
            .fetch_optional(pool)
            .await?
            .flatten();
    let Some(thread) = thread.filter(|thread| !thread.trim().is_empty()) else {
        return Ok(None);
    };
    let since = (now - Duration::minutes(COALESCE_WINDOW_MINUTES)).to_rfc3339();
    let row: Option<AnchorRow> = sqlx::query_as(
        "SELECT o.id, o.session_key, o.platform, o.text, o.posted_channel, o.posted_ts, o.delivered_at IS NOT NULL,
                json_extract((SELECT q.report_json FROM report_delivery_parts q
                               WHERE q.outbox_id = o.id ORDER BY q.rowid LIMIT 1), '$.sender')
           FROM inbox_items i
           JOIN delivery_obligations b ON b.id = ? || i.id
           JOIN report_delivery_parts p ON p.report_id = b.report_id
           JOIN chat_outbox o ON o.id = p.outbox_id
          WHERE i.source = ? AND i.thread_ref = ? AND i.id != ?
            AND o.session_key = ? AND o.cancelled_at IS NULL AND o.report_not_before IS NULL
            AND julianday(o.created_at) >= julianday(?)
            AND NOT EXISTS (
                SELECT 1 FROM report_delivery_parts q
                  JOIN delivery_obligations c ON c.report_id = q.report_id
                  JOIN inbox_decisions d ON c.id = ? || d.item_id
                 WHERE q.outbox_id = o.id AND d.status NOT IN ('open', 'dismissed'))
          ORDER BY o.id DESC LIMIT 1",
    )
    .bind(OBLIGATION_PREFIX)
    .bind(&alert.source)
    .bind(&thread)
    .bind(&alert.item_id)
    .bind(owner_session)
    .bind(since)
    .bind(OBLIGATION_PREFIX)
    .fetch_optional(pool)
    .await?;
    Ok(row
        .map(
            |(outbox_id, session, platform, text, channel, ts, delivered, first_sender)| Anchor {
                outbox_id,
                session,
                platform,
                text,
                channel,
                ts,
                delivered,
                first_sender,
            },
        )
        .filter(|anchor| anchor.text.lines().count() < MAX_COALESCED_LINES))
}

/// Adds `alert` to the conversation's `anchor` alert: a posted alert is edited where the
/// messenger can, a queued one grows before it is sent. Returns true when it was added or the gate held it back;
/// false when it could not be added (too long, the edit failed, a sender took the row), and
/// the caller posts it as an alert of its own.
async fn coalesce(
    pool: &SqlitePool,
    anchor: &Anchor,
    alert: &PendingAlert,
    report: &crate::report_gate::Report,
    obligation: &str,
) -> Result<bool> {
    let text = crate::outbound_redact::redact(&format!(
        "{}\n{}",
        anchor.text,
        continuation_line(alert, anchor.first_sender.as_deref())
    ));
    if adapter_for(&anchor.platform).is_some_and(|adapter| adapter.split(&text, false).len() != 1) {
        return Ok(false);
    }
    let stamp = crate::storage::now_rfc3339();
    if crate::report_gate::submit(pool, report).await? != crate::report_gate::Decision::Sent {
        sqlx::query(
            "INSERT INTO delivery_obligations(id, state, body, updated_at, report_id)
             VALUES(?, 'suppressed', ?, ?, ?) ON CONFLICT(id) DO NOTHING",
        )
        .bind(obligation)
        .bind(&text)
        .bind(&stamp)
        .bind(&report.id)
        .execute(pool)
        .await?;
        return Ok(true);
    }
    let edited = anchor.delivered
        && edit_posted(
            &anchor.session,
            anchor.channel.as_deref(),
            anchor.ts.as_deref(),
            &text,
        )
        .await;
    let mut tx = pool.begin_write().await?;
    let updated = if !anchor.delivered {
        // Not posted yet: the row grows only while no sender holds it.
        sqlx::query(
            "UPDATE chat_outbox SET text = ?
              WHERE id = ? AND delivered_at IS NULL AND cancelled_at IS NULL AND send_chunks_done = 0
                AND send_claim IS NULL AND send_inflight IS NULL AND send_uncertain_at IS NULL",
        )
        .bind(&text).bind(anchor.outbox_id)
        .execute(&mut *tx).await?.rows_affected()
    } else if edited {
        sqlx::query("UPDATE chat_outbox SET text = ? WHERE id = ?")
            .bind(&text)
            .bind(anchor.outbox_id)
            .execute(&mut *tx)
            .await?
            .rows_affected()
    } else {
        0
    };
    if updated != 1 {
        tx.rollback().await?;
        // Release the topic state the gate just recorded, so the item's own alert is admitted.
        sqlx::query("DELETE FROM report_topics WHERE topic_key = ? AND last_state_hash = ?")
            .bind(&report.topic_key)
            .bind(&report.state_hash)
            .execute(pool)
            .await?;
        return Ok(false);
    }
    let report_json = serde_json::to_string(report)
        .map_err(|error| crate::HubError::message(error.to_string()))?;
    sqlx::query("INSERT OR IGNORE INTO report_delivery_parts(outbox_id, report_id, report_json) VALUES(?, ?, ?)")
        .bind(anchor.outbox_id).bind(&report.id).bind(report_json)
        .execute(&mut *tx).await?;
    sqlx::query(
        "INSERT INTO delivery_obligations(id, state, body, updated_at, report_id)
         VALUES(?, 'pending', ?, ?, ?) ON CONFLICT(id) DO NOTHING",
    )
    .bind(obligation)
    .bind(&text)
    .bind(&stamp)
    .bind(&report.id)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    let alert_ref = [report_alert(report)];
    match (
        anchor.delivered,
        anchor.channel.as_deref(),
        anchor.ts.as_deref(),
    ) {
        (true, Some(channel), Some(ts)) => {
            crate::report_feedback::remember_delivered(
                pool,
                &anchor.platform,
                channel,
                ts,
                &alert_ref,
            )
            .await?;
        }
        _ => {
            crate::report_feedback::queue_for_outbox(pool, anchor.outbox_id, &alert_ref).await?;
        }
    }
    reconcile(pool).await?;
    Ok(true)
}

/// Replaces the text of the alert posted as `channel`/`ts` for `session`. False when its
/// messenger cannot edit, or the edit did not go through.
async fn edit_posted(session: &str, channel: Option<&str>, ts: Option<&str>, text: &str) -> bool {
    let adapter = crate::chat::session::SessionKey::from_storage_key(session)
        .ok()
        .and_then(|key| adapter_for(&key.platform))
        .filter(|adapter| adapter.capabilities().edit);
    let (Some(adapter), Some(channel), Some(ts)) = (adapter, channel, ts) else {
        return false;
    };
    let Some(chunk) = adapter.split(text, false).into_iter().next() else {
        return false;
    };
    match adapter.edit(channel, ts, &chunk).await {
        Ok(edited) => edited,
        Err(error) => {
            tracing::warn!(%error, "owner alert edit failed; the message gets its own alert");
            false
        }
    }
}

/// The alert [`amend_alert`] changes: outbox id, session, text, channel, ts, and whether it
/// was posted.
type AmendRow = (i64, String, String, Option<String>, Option<String>, bool);

/// Ends the first alert of `topic_key` queued no earlier than `since` with `line`, in place of
/// an earlier line that starts with `marker`: a posted alert is edited where the messenger can, a queued one
/// changes before it is sent. Posts nothing. False when there is no such alert or it could not
/// be changed.
pub async fn amend_alert(
    pool: &SqlitePool,
    topic_key: &str,
    since: &str,
    marker: &str,
    line: &str,
) -> Result<bool> {
    let row: Option<AmendRow> = sqlx::query_as(
        "SELECT o.id, o.session_key, o.text, o.posted_channel, o.posted_ts, o.delivered_at IS NOT NULL
           FROM chat_outbox o
          WHERE o.cancelled_at IS NULL AND julianday(o.created_at) >= julianday(?)
            AND EXISTS (SELECT 1 FROM report_delivery_parts p
                         WHERE p.outbox_id = o.id AND json_extract(p.report_json, '$.topic_key') = ?)
          ORDER BY o.id LIMIT 1",
    )
    .bind(since)
    .bind(topic_key)
    .fetch_optional(pool)
    .await?;
    let Some((outbox_id, session, text, channel, ts, delivered)) = row else {
        return Ok(false);
    };
    let mut lines: Vec<&str> = text
        .lines()
        .filter(|kept| !kept.starts_with(marker))
        .collect();
    lines.push(line);
    let text = crate::outbound_redact::redact(&lines.join("\n"));
    let updated = if delivered {
        if !edit_posted(&session, channel.as_deref(), ts.as_deref(), &text).await {
            return Ok(false);
        }
        sqlx::query("UPDATE chat_outbox SET text = ? WHERE id = ?")
            .bind(&text)
            .bind(outbox_id)
            .execute(pool)
            .await?
            .rows_affected()
    } else {
        // Not posted yet: the row changes only while no sender holds it.
        sqlx::query(
            "UPDATE chat_outbox SET text = ?
              WHERE id = ? AND delivered_at IS NULL AND cancelled_at IS NULL AND send_chunks_done = 0
                AND send_claim IS NULL AND send_inflight IS NULL AND send_uncertain_at IS NULL",
        )
        .bind(&text)
        .bind(outbox_id)
        .execute(pool)
        .await?
        .rows_affected()
    };
    Ok(updated == 1)
}

/// omo's `OwnerAlerter::send_owner_alert`: one line to the owner's DM through the report
/// gate. The text is the topic, so the same line is said once. A line has no item behind it, so
/// it opts in to the identical-text check. Returns true when it was sent and a transport took it.
pub async fn notify_owner(pool: &SqlitePool, owner_session: &str, text: &str) -> Result<bool> {
    notify_report(pool, owner_session, &hub_report(text)).await
}

/// The report of [`notify_owner`].
pub fn hub_report(text: &str) -> crate::report_gate::Report {
    crate::report_gate::Report::new(
        uuid::Uuid::new_v4().to_string(),
        "hub",
        format!("hub:{}", crate::report_gate::state_hash(text)),
        crate::report_gate::Salience::Action,
        text,
    )
    .repeat_by_text()
}

/// Submits a report to the gate and, only when it is `Sent`, posts its body to the owner's
/// DM, kept in the outbox so the retry sends it if no transport takes it now.
pub async fn notify_report(
    pool: &SqlitePool,
    owner_session: &str,
    report: &crate::report_gate::Report,
) -> Result<bool> {
    let (_, outbox_id) = crate::report_gate::queue(pool, owner_session, report, false).await?;
    let Some(outbox_id) = outbox_id else {
        return Ok(false);
    };
    let posted =
        crate::chat::reply::deliver_stored_posted(pool, outbox_id, owner_session, &report.body)
            .await?;
    if let Some(posted) = &posted {
        crate::report_feedback::posted_from_outbox(pool, outbox_id, posted).await?;
    }
    Ok(posted.is_some())
}

/// The alert a gate report stands for, so an owner reply to it can name its kind.
pub fn report_alert(report: &crate::report_gate::Report) -> crate::report_feedback::AlertRef {
    crate::report_feedback::AlertRef {
        source: report.source.clone(),
        sender: report
            .sender
            .clone()
            .filter(|sender| !sender.trim().is_empty()),
        subject: Some(report.quote.clone().unwrap_or_else(|| report.body.clone())),
        topic_key: Some(report.topic_key.clone()),
        alert_ref: report.id.clone(),
    }
}

/// Posts one queued owner-alert outbox row now. On a post its alert is remembered by the
/// Slack message and the obligation is reconciled; otherwise the outbox retry posts it later
/// and remembers it then.
pub async fn post_queued(
    pool: &SqlitePool,
    outbox_id: i64,
    owner_session: &str,
    text: &str,
) -> Result<()> {
    match crate::chat::reply::deliver_stored_posted(pool, outbox_id, owner_session, text).await {
        Ok(Some(posted)) => {
            crate::report_feedback::posted_from_outbox(pool, outbox_id, &posted).await?;
            reconcile(pool).await?;
        }
        Ok(None) => tracing::warn!("owner alert is queued; no transport took it yet"),
        Err(error) => {
            tracing::warn!(%error, "owner alert post failed; the outbox retry will send it")
        }
    }
    Ok(())
}

/// omo's Full Disk Access owner DM: once per hub binary identity (`identity`, e.g. size and
/// mtime), recorded in one marker file so a rebuilt binary that lost the grant alerts again
/// and markers never accumulate. Returns true when it alerted.
pub async fn alert_missing_full_disk_access(
    pool: &SqlitePool,
    owner_session: &str,
    denied: bool,
    marker: &std::path::Path,
    identity: &str,
) -> Result<bool> {
    if !denied {
        return Ok(false);
    }
    if tokio::fs::read_to_string(marker).await.ok().as_deref() == Some(identity) {
        return Ok(false);
    }
    // One topic whose state is the binary identity: a rebuilt binary is a new state.
    let report = crate::report_gate::Report::new(
        uuid::Uuid::new_v4().to_string(),
        "hub",
        "hub:full-disk-access",
        crate::report_gate::Salience::Action,
        crate::locale::text(
            "⚠️ Ferryx Daemon에 전체 디스크 접근(Full Disk Access) 권한이 없어 iMessage·메일·Safari 데이터를 읽지 못합니다. 시스템 설정 → 개인정보 보호 및 보안 → 전체 디스크 접근에서 Ferryx Daemon을 켠 뒤 다시 시작해 주세요.",
            "⚠️ Ferryx Daemon has no Full Disk Access, so it cannot read iMessage, Mail or Safari data. Turn Ferryx Daemon on in System Settings → Privacy & Security → Full Disk Access, then restart it.",
        ),
    )
    .with_state(&format!("denied:{identity}"));
    notify_report(pool, owner_session, &report).await?;
    if let Some(parent) = marker.parent() {
        let _ = tokio::fs::create_dir_all(parent).await;
    }
    if let Err(error) = tokio::fs::write(marker, identity).await {
        tracing::warn!(%error, "full disk access alert marker was not written");
    }
    Ok(true)
}

/// Marks owner-alert obligations delivered once their outbox line went out.
pub async fn reconcile(pool: &SqlitePool) -> Result<u64> {
    let updated = sqlx::query(
        "UPDATE delivery_obligations SET state = 'delivered', updated_at = ?
          WHERE id >= ? AND id < ?
            AND state = 'pending'
            AND (
                (delivery_obligations.report_id IS NOT NULL AND EXISTS (
                    SELECT 1 FROM report_delivery_parts p
                    JOIN chat_outbox o ON o.id = p.outbox_id
                    WHERE p.report_id = delivery_obligations.report_id
                      AND o.delivered_at IS NOT NULL AND o.cancelled_at IS NULL))
                OR (delivery_obligations.report_id IS NULL AND EXISTS (
                    SELECT 1 FROM chat_outbox o
                    WHERE o.text = delivery_obligations.body
                      AND o.delivered_at IS NOT NULL AND o.cancelled_at IS NULL))
            )",
    )
    .bind(crate::storage::now_rfc3339())
    .bind(OBLIGATION_PREFIX)
    .bind(OBLIGATION_PREFIX_END)
    .execute(pool)
    .await?;
    Ok(updated.rows_affected())
}

/// Settles missing deliveries and expires owner alerts in one atomic, repeatable pass.
/// The summary is queued in the same transaction as cancellation: a retry or another hub
/// sees no newly cancelled rows and cannot queue a second summary for that batch.
pub async fn repair_orphaned_obligations(
    pool: &SqlitePool,
    owner_session: &str,
    now: DateTime<Utc>,
) -> Result<u64> {
    let mut tx = pool.begin_write().await?;
    let stamp = now.to_rfc3339();
    let cutoff = (now - Duration::hours(MAX_ALERT_AGE_HOURS)).to_rfc3339();
    let terminated = sqlx::query(
        "UPDATE chat_outbox SET cancelled_at = ?
          WHERE delivered_at IS NULL AND cancelled_at IS NULL
            AND julianday(created_at) < julianday(?)
            AND (
                EXISTS (
                    SELECT 1 FROM report_delivery_parts p
                    JOIN delivery_obligations d ON d.report_id = p.report_id
                    WHERE p.outbox_id = chat_outbox.id
                      AND d.id >= ? AND d.id < ?)
                OR EXISTS (
                    SELECT 1 FROM delivery_obligations d
                    WHERE d.id >= ? AND d.id < ?
                      AND d.report_id IS NULL AND d.body = chat_outbox.text)
            )",
    )
    .bind(&stamp)
    .bind(&cutoff)
    .bind(OBLIGATION_PREFIX)
    .bind(OBLIGATION_PREFIX_END)
    .bind(OBLIGATION_PREFIX)
    .bind(OBLIGATION_PREFIX_END)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    let settled = sqlx::query(
        "UPDATE delivery_obligations SET state = 'suppressed', updated_at = ?
          WHERE state = 'pending' AND id >= ? AND id < ?
            -- A report still waiting in the daily digest is not orphaned: its line is queued
            -- at the digest hour, and its obligation settles through reconcile once that line
            -- goes out. Suppressing it here would report the item as never delivered.
            AND NOT EXISTS (SELECT 1 FROM report_digest_pending g
                             WHERE g.report_id = delivery_obligations.report_id)
            AND NOT (
                (delivery_obligations.report_id IS NOT NULL AND EXISTS (
                    SELECT 1 FROM report_delivery_parts p
                    JOIN chat_outbox o ON o.id = p.outbox_id
                    WHERE p.report_id = delivery_obligations.report_id
                      AND (o.delivered_at IS NOT NULL OR o.cancelled_at IS NULL)))
                OR (delivery_obligations.report_id IS NULL AND EXISTS (
                    SELECT 1 FROM chat_outbox o
                    WHERE o.text = delivery_obligations.body
                      AND (o.delivered_at IS NOT NULL OR o.cancelled_at IS NULL)))
            )",
    )
    .bind(&stamp)
    .bind(OBLIGATION_PREFIX)
    .bind(OBLIGATION_PREFIX_END)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    if terminated > 0 {
        let platform = crate::chat::session::SessionKey::from_storage_key(owner_session)
            .map_or_else(|_| default_home().id().to_owned(), |key| key.platform);
        let text = crate::locale::current()
            .pick(
                &format!("재시도 기한이 지난 소유자 알림 {terminated}건을 취소했습니다."),
                &format!("Cancelled {terminated} owner alerts after their retry window expired."),
            )
            .to_owned();
        sqlx::query(
            "INSERT INTO chat_outbox(session_key, platform, text, created_at) VALUES(?, ?, ?, ?)",
        )
        .bind(owner_session)
        .bind(platform)
        .bind(crate::outbound_redact::redact(&text))
        .bind(&stamp)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(settled)
}

/// Re-issues the owner notice of `obligation` as `report` rendered as `text`, keyed by version
/// ([`crate::report_gate::report_version`]: gate verdict and body, never evidence). The same
/// version, or a past row with no version (NULL, never backfilled: its mapping is ambiguous),
/// keeps the notice: same report id, no outbox row; a NULL row only records the version.
/// A changed version mints a new report id, cancels the old unsent line, and swaps the
/// obligation's link to the new report. Returns the report id the obligation now stands for.
/// A coalesced notice (its line is shared with other reports via [`coalesce`], or it has no
/// outbox line of its own) is left alone on a version change: no new line, no cancel, no
/// version stamp, so another item's alert in the shared line can never be lost.
pub async fn reissue(
    pool: &SqlitePool,
    owner_session: &str,
    obligation: &str,
    report: &crate::report_gate::Report,
    text: &str,
) -> Result<Option<String>> {
    let version = crate::report_gate::report_version(report);
    let mut tx = pool.begin_write().await?;
    let row: Option<(Option<String>, Option<String>)> =
        sqlx::query_as("SELECT report_id, version FROM delivery_obligations WHERE id = ?")
            .bind(obligation)
            .fetch_optional(&mut *tx)
            .await?;
    let Some((current, stored)) = row else {
        tx.rollback().await?;
        return Ok(None);
    };
    if stored.as_deref() == Some(version.as_str()) {
        tx.rollback().await?;
        return Ok(current);
    }
    // Dedicated means: the current report owns at least one outbox line, and none of its lines
    // carries another report. Anything else is coalesced and must not cancel the shared row.
    let (owned, shared): (i64, i64) = sqlx::query_as(
        "SELECT COUNT(*), COALESCE(SUM((SELECT COUNT(DISTINCT q.report_id) FROM report_delivery_parts q
                                         WHERE q.outbox_id = p.outbox_id) > 1), 0)
           FROM report_delivery_parts p WHERE p.report_id = ?",
    ).bind(current.as_deref()).fetch_one(&mut *tx).await?;
    if current.is_none() || owned == 0 || shared > 0 {
        tracing::debug!(%obligation, owned, shared, "coalesced owner notice left alone on reissue");
        tx.rollback().await?;
        return Ok(current);
    }
    if stored.is_none() {
        // Only a dedicated notice is adopted; a coalesced NULL row was left alone above.
        sqlx::query("UPDATE delivery_obligations SET version = ? WHERE id = ? AND version IS NULL")
            .bind(&version)
            .bind(obligation)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        return Ok(current);
    }
    let mut fresh = report.clone();
    fresh.id = uuid::Uuid::new_v4().to_string();
    // The production state is fixed per item (`open:<item_id>`), so the gate would drop the
    // changed notice as a duplicate. Only a version mismatch reaches here, so folding the
    // version into the state never lets an unchanged notice through.
    fresh = fresh.with_state(&format!(
        "open:{}#v{}",
        obligation.trim_start_matches(OBLIGATION_PREFIX),
        &version[..12]
    ));
    let (decision, outbox_id) =
        crate::report_gate::queue_delivery_in(&mut tx, owner_session, &fresh, false, text, None)
            .await?;
    // A digest verdict (a KakaoTalk message the owner read in the app meanwhile) is still a
    // delivery: the old line is cancelled and the obligation waits for the digest line.
    if outbox_id.is_none() && decision != crate::report_gate::Decision::Digest {
        // The gate held the new version back; the obligation keeps its link.
        tx.rollback().await?;
        return Ok(current);
    }
    let now = crate::storage::now_rfc3339();
    if let Some(old) = &current {
        sqlx::query(
            "UPDATE chat_outbox SET cancelled_at = ? WHERE delivered_at IS NULL AND cancelled_at IS NULL
               AND id IN (SELECT outbox_id FROM report_delivery_parts WHERE report_id = ?)",
        ).bind(&now).bind(old).execute(&mut *tx).await?;
    }
    sqlx::query(
        "UPDATE delivery_obligations SET report_id = ?, version = ?, body = ?, state = 'pending', updated_at = ?
          WHERE id = ?",
    ).bind(&fresh.id).bind(&version).bind(text).bind(&now).bind(obligation).execute(&mut *tx).await?;
    tx.commit().await?;
    Ok(Some(fresh.id))
}

/// Earlier builds queued owner alerts under the lead lane name ("meta"), which no transport
/// delivers, and marked them delivered anyway. Recent such lines are re-addressed to the
/// owner session and their obligations reopened, so the outbox retry sends them.
pub async fn repair_misrouted(
    pool: &SqlitePool,
    owner_session: &str,
    now: DateTime<Utc>,
) -> Result<u64> {
    let since = (now - Duration::hours(MAX_ALERT_AGE_HOURS)).to_rfc3339();
    let rows: Vec<(i64, String, String)> = sqlx::query_as(
        "SELECT id, session_key, text FROM chat_outbox
          WHERE delivered_at IS NULL AND cancelled_at IS NULL AND julianday(created_at) >= julianday(?)
            AND text IN (SELECT body FROM delivery_obligations WHERE id >= ? AND id < ?)",
    )
    .bind(&since)
    .bind(OBLIGATION_PREFIX)
    .bind(OBLIGATION_PREFIX_END)
    .fetch_all(pool)
    .await?;
    let mut repaired = 0u64;
    for (id, key, text) in rows {
        if crate::chat::session::SessionKey::from_storage_key(&key).is_ok() {
            continue;
        }
        sqlx::query("UPDATE chat_outbox SET session_key = ? WHERE id = ?")
            .bind(owner_session)
            .bind(id)
            .execute(pool)
            .await?;
        sqlx::query(
            "UPDATE delivery_obligations SET state = 'pending', updated_at = ?
              WHERE id >= ? AND id < ? AND body = ? AND state = 'delivered'",
        )
        .bind(now.to_rfc3339())
        .bind(OBLIGATION_PREFIX)
        .bind(OBLIGATION_PREFIX_END)
        .bind(&text)
        .execute(pool)
        .await?;
        repaired += 1;
    }
    Ok(repaired)
}

/// How often overdue reply commitments and report lessons are swept
/// (docs/design/hub-owner-reporting.md section 5).
const COMMITMENT_SWEEP_EVERY: std::time::Duration = std::time::Duration::from_secs(600);

/// Posts one follow-up per overdue commitment in the conversation it was made in, on any
/// messenger, and settles the report lessons nobody objected to for a week.
pub async fn sweep_commitments(pool: &SqlitePool, now: DateTime<Utc>) {
    match crate::commitments::sweep(pool, now).await {
        Ok(follow_ups) => {
            for follow_up in follow_ups {
                let Some(outbox_id) = follow_up.outbox_id else {
                    continue;
                };
                let session = crate::commitments::conversation_of(&follow_up.thread_ref);
                if let Err(error) =
                    post_queued(pool, outbox_id, &session.storage_key(), &follow_up.body_ko).await
                {
                    tracing::warn!(%error, "commitment follow-up remains in the delivery outbox");
                }
            }
        }
        Err(error) => tracing::warn!(%error, "commitment sweep failed"),
    }
    match crate::supervisor::lessons::sweep_report_outcomes(pool, now).await {
        Ok(0) => {}
        Ok(settled) => tracing::info!(settled, "report lessons settled helped"),
        Err(error) => tracing::warn!(%error, "report lesson sweep failed"),
    }
}

/// Keeps the outbox moving for the life of the hub: re-addresses misrouted owner alerts once,
/// then every minute retries stored replies a transport has not taken yet (a Slack outage, a
/// token that arrived late) and marks owner alerts delivered once their line went out. A
/// supervisor role entering failure ([`crate::supervisor::role_health::alert_wake`]) is told
/// to the owner at once, between two ticks.
pub async fn serve_delivery(pool: SqlitePool, owner_session: String) {
    if let Err(error) = crate::chat::reply::note_owner_address(&pool, &owner_session).await {
        tracing::warn!(%error, "the owner's own chat was not recorded");
    }
    match repair_misrouted(&pool, &owner_session, Utc::now()).await {
        Ok(0) => {}
        Ok(count) => tracing::info!(count, "owner alerts re-addressed to the owner session"),
        Err(error) => tracing::warn!(%error, "owner alert repair failed"),
    }
    let wake = crate::supervisor::role_health::alert_wake();
    let mut last_sweep: Option<std::time::Instant> = None;
    loop {
        delivery_tick(&pool, &owner_session).await;
        if last_sweep.is_none_or(|at| at.elapsed() >= COMMITMENT_SWEEP_EVERY) {
            last_sweep = Some(std::time::Instant::now());
            sweep_commitments(&pool, Utc::now()).await;
        }
        let next_tick = tokio::time::sleep(std::time::Duration::from_secs(60));
        tokio::pin!(next_tick);
        loop {
            tokio::select! {
                () = &mut next_tick => break,
                () = wake.notified() => alert_roles(&pool, &owner_session).await,
            }
        }
    }
}

/// A supervisor role or owner request entering or leaving failure is told to the owner once
/// each way.
async fn alert_roles(pool: &SqlitePool, owner_session: &str) {
    if let Err(error) = crate::supervisor::role_health::alert_owner(pool, owner_session).await {
        tracing::warn!(%error, "supervisor role health alerts were not sent");
    }
}

pub async fn delivery_tick(pool: &SqlitePool, owner_session: &str) {
    // First, so no failing step below can hold back a role alert.
    alert_roles(pool, owner_session).await;
    if let Err(error) = repair_orphaned_obligations(pool, owner_session, Utc::now()).await {
        tracing::warn!(%error, "orphaned owner alert repair failed");
        return;
    }
    let digest_session = match imported_home(pool).await {
        Ok(Some((adapter, channel))) => crate::chat::session::SessionKey::new(
            adapter.id(),
            None::<String>,
            channel,
            None::<String>,
            "owner",
        )
        .storage_key(),
        Ok(None) => owner_session.to_owned(),
        Err(error) => {
            tracing::warn!(%error, "digest home unavailable; using owner session");
            owner_session.to_owned()
        }
    };
    if let Err(error) = crate::report_gate::queue_digest(pool, &digest_session, Utc::now()).await {
        tracing::warn!(%error, "report digest was not queued");
    }
    match crate::chat::reply::flush_stale(
        pool,
        crate::chat::reply::OUTBOX_SETTLE,
        Duration::hours(MAX_ALERT_AGE_HOURS),
    )
    .await
    {
        Ok(0) => {}
        Ok(count) => tracing::info!(count, "stored chat replies delivered"),
        Err(error) => tracing::warn!(%error, "chat outbox retry failed"),
    }
    if let Err(error) = reconcile(pool).await {
        tracing::warn!(%error, "owner alert reconcile failed");
    }
    let ports = crate::ports::ports();
    // A goal report whose Slack post has no recorded receipt is settled by reading its thread.
    if let Err(error) = ports.reconcile_uncertain_reports(pool).await {
        tracing::warn!(%error, "uncertain goal reports were not reconciled");
    }
    // After the flush and reconcile: only notices still pending once delivery settled are
    // re-issued, so a line that was just sent is never replaced behind the owner's back.
    match reissuable_alerts(pool, Utc::now()).await {
        Ok(alerts) => {
            let rules = crate::inbox_prefilter::PrefilterRules::from_home();
            for alert in &alerts {
                let obligation = format!("{OBLIGATION_PREFIX}{}", alert.item_id);
                let brief = if alert.source == "mail" {
                    crate::mail_brief::for_item(&alert.item_id).await
                } else {
                    None
                };
                let text = alert_text(alert, brief.as_ref());
                if let Err(error) = reissue(
                    pool,
                    owner_session,
                    &obligation,
                    &alert_report(alert, brief.as_ref(), &rules),
                    &text,
                )
                .await
                {
                    tracing::warn!(%error, %obligation, "owner alert reissue failed");
                }
            }
        }
        Err(error) => tracing::warn!(%error, "owner alerts to reissue unavailable"),
    }
    if let Err(error) = ports.drain_deferred_attachments(pool).await {
        tracing::warn!(%error, "deferred attachments could not be drained");
    }
    if let Err(error) = ports.reconcile_report_cards(pool).await {
        tracing::warn!(%error, "report cards could not be reconciled");
    }
}

pub async fn delivered(pool: &SqlitePool, item_id: &str) -> Result<bool> {
    let state: Option<String> =
        sqlx::query_scalar("SELECT state FROM delivery_obligations WHERE id = ?")
            .bind(format!("{OBLIGATION_PREFIX}{item_id}"))
            .fetch_optional(pool)
            .await?;
    Ok(state.as_deref() == Some("delivered"))
}

#[cfg(test)]
mod tests {
    #[tokio::test]
    async fn an_overdue_promise_made_on_telegram_is_followed_up_in_that_chat_without_slack() {
        let pool = crate::storage::memory().await.unwrap();
        let chat = crate::chat::session::SessionKey::new(
            "telegram",
            None::<String>,
            "42",
            None::<String>,
            "owner",
        );
        let past = chrono::Utc::now() - chrono::Duration::hours(2);
        crate::commitments::record(
            &pool,
            &chat.storage_key(),
            "outbox:7",
            "report the deploy",
            past,
            None,
        )
        .await
        .unwrap();
        super::sweep_commitments(&pool, chrono::Utc::now()).await;
        let queued: Vec<(String, String)> =
            sqlx::query_as("SELECT session_key, platform FROM chat_outbox")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert_eq!(queued, vec![(chat.storage_key(), "telegram".to_owned())]);
    }

    #[test]
    fn a_commitment_of_an_older_build_still_names_its_slack_thread() {
        let key = crate::commitments::conversation_of("C1:1.0");
        assert_eq!(
            (
                key.platform.as_str(),
                key.channel_id.as_str(),
                key.thread_id.as_deref()
            ),
            ("slack", "C1", Some("1.0"))
        );
    }

    use super::*;

    fn no_rules() -> crate::inbox_prefilter::PrefilterRules {
        crate::inbox_prefilter::PrefilterRules::default()
    }

    #[tokio::test]
    async fn an_evidence_only_rewrite_keeps_the_report_id_and_queues_nothing() {
        // Given a queued owner notice.
        let pool = crate::storage::memory().await.unwrap();
        let obligation = format!("{OBLIGATION_PREFIX}ev");
        let report = crate::report_gate::Report::new(
            "r-ev",
            "mail",
            "inbox:ev",
            crate::report_gate::Salience::Action,
            "확인이 필요합니다.",
        )
        .with_quote("subject v1");
        crate::report_gate::queue_delivery(
            &pool,
            "owner",
            &report,
            false,
            "line v1",
            Some(&obligation),
        )
        .await
        .unwrap();
        let before = live_outbox(&pool).await;

        // When the same episode is rewritten with only its evidence changed.
        let rewritten = report
            .clone()
            .with_quote("subject v2")
            .with_sender("other@example.com");
        let id = reissue(&pool, "owner", &obligation, &rewritten, "line v2")
            .await
            .unwrap();

        // Then it is the same notice: same report id, no new outbox row.
        assert_eq!(id.as_deref(), Some("r-ev"));
        assert_eq!(live_outbox(&pool).await, before);
    }

    #[tokio::test]
    async fn a_changed_body_under_the_fixed_production_state_mints_a_new_report_and_line() {
        // Given a queued owner notice under the production state `open:<item_id>`.
        let pool = crate::storage::memory().await.unwrap();
        let obligation = format!("{OBLIGATION_PREFIX}body");
        let report = crate::report_gate::Report::new(
            "r-body",
            "mail",
            "inbox:body",
            crate::report_gate::Salience::Action,
            "첫 번째 요청입니다.",
        )
        .with_state("open:body");
        crate::report_gate::queue_delivery(
            &pool,
            "owner",
            &report,
            false,
            "line v1",
            Some(&obligation),
        )
        .await
        .unwrap();

        // When the same episode is re-issued with a changed body but the same fixed state.
        let changed = crate::report_gate::Report::new(
            "r-body",
            "mail",
            "inbox:body",
            crate::report_gate::Salience::Action,
            "요청이 바뀌었습니다.",
        )
        .with_state("open:body");
        let id = reissue(&pool, "owner", &obligation, &changed, "line v2")
            .await
            .unwrap()
            .unwrap();

        // Then a new report id is linked, a new outbox row exists, and only the new line is live.
        assert_ne!(id, "r-body");
        let linked: String =
            sqlx::query_scalar("SELECT report_id FROM delivery_obligations WHERE id = ?")
                .bind(&obligation)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(linked, id);
        let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM chat_outbox")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(rows, 2);
        let parts: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM report_delivery_parts WHERE report_id = ?")
                .bind(&id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(parts, 1);
        assert_eq!(live_outbox(&pool).await, vec!["line v2".to_owned()]);
    }

    #[tokio::test]
    async fn an_unchanged_notice_does_nothing() {
        // Given a queued owner notice under the production state.
        let pool = crate::storage::memory().await.unwrap();
        let obligation = format!("{OBLIGATION_PREFIX}same");
        let report = crate::report_gate::Report::new(
            "r-same",
            "mail",
            "inbox:same",
            crate::report_gate::Salience::Action,
            "그대로입니다.",
        )
        .with_state("open:same");
        crate::report_gate::queue_delivery(
            &pool,
            "owner",
            &report,
            false,
            "line v1",
            Some(&obligation),
        )
        .await
        .unwrap();
        let before = live_outbox(&pool).await;

        // When it is re-issued unchanged.
        let id = reissue(&pool, "owner", &obligation, &report, "line v1")
            .await
            .unwrap();

        // Then nothing moves.
        assert_eq!(id.as_deref(), Some("r-same"));
        assert_eq!(live_outbox(&pool).await, before);
        let linked: String =
            sqlx::query_scalar("SELECT report_id FROM delivery_obligations WHERE id = ?")
                .bind(&obligation)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(linked, "r-same");
    }

    #[tokio::test]
    async fn a_coalesced_notice_never_cancels_its_shared_line() {
        // Given an anchor notice with its own line, and a second item coalesced into that line.
        let pool = crate::storage::memory().await.unwrap();
        let anchor = format!("{OBLIGATION_PREFIX}anchor");
        let joined = format!("{OBLIGATION_PREFIX}joined");
        let first = crate::report_gate::Report::new(
            "r-anchor",
            "kakao",
            "inbox:anchor",
            crate::report_gate::Salience::Action,
            "첫 메시지입니다.",
        );
        crate::report_gate::queue_delivery(&pool, "owner", &first, false, "line a", Some(&anchor))
            .await
            .unwrap();
        let outbox_id: i64 = sqlx::query_scalar(
            "SELECT outbox_id FROM report_delivery_parts WHERE report_id = 'r-anchor'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        let second = crate::report_gate::Report::new(
            "r-joined",
            "kakao",
            "inbox:joined",
            crate::report_gate::Salience::Action,
            "두 번째 메시지입니다.",
        );
        sqlx::query("UPDATE chat_outbox SET text = 'line a\nline b' WHERE id = ?")
            .bind(outbox_id)
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO report_delivery_parts(outbox_id, report_id, report_json) VALUES(?, ?, ?)",
        )
        .bind(outbox_id)
        .bind("r-joined")
        .bind(serde_json::to_string(&second).unwrap())
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO delivery_obligations(id, state, body, updated_at, report_id, version)
            VALUES(?, 'pending', 'line a\nline b', '2026-11-12T00:00:00Z', 'r-joined', ?)",
        )
        .bind(&joined)
        .bind(crate::report_gate::report_version(&second))
        .execute(&pool)
        .await
        .unwrap();

        // When either item is re-issued with a changed body.
        let joined_v2 = crate::report_gate::Report::new(
            "r-joined",
            "kakao",
            "inbox:joined",
            crate::report_gate::Salience::Action,
            "바뀐 두 번째입니다.",
        );
        let anchor_v2 = crate::report_gate::Report::new(
            "r-anchor",
            "kakao",
            "inbox:anchor",
            crate::report_gate::Salience::Action,
            "바뀐 첫 번째입니다.",
        );
        let joined_id = reissue(&pool, "owner", &joined, &joined_v2, "line b2")
            .await
            .unwrap();
        let anchor_id = reissue(&pool, "owner", &anchor, &anchor_v2, "line a2")
            .await
            .unwrap();

        // Then the shared line stays live with both alerts, and both links are unchanged.
        assert_eq!(joined_id.as_deref(), Some("r-joined"));
        assert_eq!(anchor_id.as_deref(), Some("r-anchor"));
        assert_eq!(live_outbox(&pool).await, vec!["line a\nline b".to_owned()]);
        let cancelled: Option<String> =
            sqlx::query_scalar("SELECT cancelled_at FROM chat_outbox WHERE id = ?")
                .bind(outbox_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert!(cancelled.is_none());
        let links: Vec<(String, String)> =
            sqlx::query_as("SELECT id, report_id FROM delivery_obligations ORDER BY id")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert_eq!(
            links,
            vec![
                (anchor.clone(), "r-anchor".to_owned()),
                (joined.clone(), "r-joined".to_owned())
            ]
        );
    }

    #[tokio::test]
    async fn a_coalesced_null_version_row_is_never_stamped_or_cancelled() {
        // Given an anchor line shared with a coalesced item whose obligation has no version.
        let pool = crate::storage::memory().await.unwrap();
        let anchor = format!("{OBLIGATION_PREFIX}nanchor");
        let joined = format!("{OBLIGATION_PREFIX}njoined");
        let first = crate::report_gate::Report::new(
            "r-nanchor",
            "kakao",
            "inbox:nanchor",
            crate::report_gate::Salience::Action,
            "첫 메시지입니다.",
        )
        .with_state("open:nanchor");
        crate::report_gate::queue_delivery(&pool, "owner", &first, false, "line a", Some(&anchor))
            .await
            .unwrap();
        let outbox_id: i64 = sqlx::query_scalar(
            "SELECT outbox_id FROM report_delivery_parts WHERE report_id = 'r-nanchor'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        let second = crate::report_gate::Report::new(
            "r-njoined",
            "kakao",
            "inbox:njoined",
            crate::report_gate::Salience::Action,
            "두 번째 메시지입니다.",
        )
        .with_state("open:njoined");
        sqlx::query("UPDATE chat_outbox SET text = 'line a\nline b' WHERE id = ?")
            .bind(outbox_id)
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO report_delivery_parts(outbox_id, report_id, report_json) VALUES(?, ?, ?)",
        )
        .bind(outbox_id)
        .bind("r-njoined")
        .bind(serde_json::to_string(&second).unwrap())
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO delivery_obligations(id, state, body, updated_at, report_id, version)
            VALUES(?, 'pending', 'line a\nline b', '2026-11-12T00:00:00Z', 'r-njoined', NULL)",
        )
        .bind(&joined)
        .execute(&pool)
        .await
        .unwrap();

        // When the coalesced item is re-issued, unchanged and then changed.
        let changed = crate::report_gate::Report::new(
            "r-njoined",
            "kakao",
            "inbox:njoined",
            crate::report_gate::Salience::Action,
            "바뀐 두 번째입니다.",
        )
        .with_state("open:njoined");
        let same_id = reissue(&pool, "owner", &joined, &second, "line b")
            .await
            .unwrap();
        let changed_id = reissue(&pool, "owner", &joined, &changed, "line b2")
            .await
            .unwrap();

        // Then the row keeps no version, its link is unchanged, and the shared line stays live.
        assert_eq!(same_id.as_deref(), Some("r-njoined"));
        assert_eq!(changed_id.as_deref(), Some("r-njoined"));
        let version: Option<String> =
            sqlx::query_scalar("SELECT version FROM delivery_obligations WHERE id = ?")
                .bind(&joined)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert!(version.is_none());
        let cancelled: Option<String> =
            sqlx::query_scalar("SELECT cancelled_at FROM chat_outbox WHERE id = ?")
                .bind(outbox_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert!(cancelled.is_none());
        assert_eq!(live_outbox(&pool).await, vec!["line a\nline b".to_owned()]);
    }

    #[tokio::test]
    async fn a_null_version_row_is_adopted_not_reissued() {
        // Given a past obligation written before versions were stored.
        let pool = crate::storage::memory().await.unwrap();
        let obligation = format!("{OBLIGATION_PREFIX}old");
        let report = crate::report_gate::Report::new(
            "r-old",
            "mail",
            "inbox:old",
            crate::report_gate::Salience::Action,
            "예전 알림입니다.",
        );
        crate::report_gate::queue_delivery(
            &pool,
            "owner",
            &report,
            false,
            "line old",
            Some(&obligation),
        )
        .await
        .unwrap();
        sqlx::query("UPDATE delivery_obligations SET version = NULL WHERE id = ?")
            .bind(&obligation)
            .execute(&pool)
            .await
            .unwrap();
        let before = live_outbox(&pool).await;

        // When it is re-issued, even with a different body.
        let changed = crate::report_gate::Report::new(
            "r-old",
            "mail",
            "inbox:old",
            crate::report_gate::Salience::Action,
            "다른 문구입니다.",
        );
        let id = reissue(&pool, "owner", &obligation, &changed, "line new")
            .await
            .unwrap();

        // Then NULL is not read as a change: same id, no new line, the version is recorded.
        assert_eq!(id.as_deref(), Some("r-old"));
        assert_eq!(live_outbox(&pool).await, before);
        let version: Option<String> =
            sqlx::query_scalar("SELECT version FROM delivery_obligations WHERE id = ?")
                .bind(&obligation)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(version, Some(crate::report_gate::report_version(&changed)));
    }

    #[tokio::test]
    async fn orphan_repair_settles_only_terminal_rows_and_queues_one_summary() {
        let pool = crate::storage::memory().await.unwrap();
        let now = DateTime::parse_from_rfc3339("2026-11-12T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let session = crate::chat::session::SessionKey::new(
            "slack",
            None::<String>,
            "C-owner",
            None::<String>,
            "U-owner",
        )
        .storage_key();
        for (name, age) in [
            ("orphan", None),
            ("recent", Some(1)),
            ("boundary", Some(24)),
            ("old-a", Some(25)),
            ("old-b", Some(48)),
        ] {
            let report_id = format!("report-{name}");
            sqlx::query(
                "INSERT INTO delivery_obligations(id, state, body, updated_at, report_id)
                VALUES(?, 'pending', ?, ?, ?)",
            )
            .bind(format!("{OBLIGATION_PREFIX}{name}"))
            .bind(name)
            .bind(now.to_rfc3339())
            .bind(&report_id)
            .execute(&pool)
            .await
            .unwrap();
            if let Some(hours) = age {
                let id = sqlx::query(
                    "INSERT INTO chat_outbox(session_key, platform, text, created_at)
                    VALUES(?, 'slack', ?, ?)",
                )
                .bind(&session)
                .bind(name)
                .bind((now - Duration::hours(hours)).to_rfc3339())
                .execute(&pool)
                .await
                .unwrap()
                .last_insert_rowid();
                let report = crate::report_gate::Report::new(
                    &report_id,
                    "mail",
                    format!("inbox:{name}"),
                    crate::report_gate::Salience::Action,
                    name,
                );
                sqlx::query("INSERT INTO report_delivery_parts(outbox_id, report_id, report_json) VALUES(?, ?, ?)")
                    .bind(id).bind(report_id).bind(serde_json::to_string(&report).unwrap())
                    .execute(&pool).await.unwrap();
            }
        }
        assert_eq!(
            repair_orphaned_obligations(&pool, &session, now)
                .await
                .unwrap(),
            3
        );
        let states: Vec<(String, String)> =
            sqlx::query_as("SELECT body, state FROM delivery_obligations ORDER BY body")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert_eq!(
            states,
            vec![
                ("boundary".to_owned(), "pending".to_owned()),
                ("old-a".to_owned(), "suppressed".to_owned()),
                ("old-b".to_owned(), "suppressed".to_owned()),
                ("orphan".to_owned(), "suppressed".to_owned()),
                ("recent".to_owned(), "pending".to_owned()),
            ]
        );
        let rows: Vec<(i64, String, Option<String>, Option<String>)> = sqlx::query_as(
            "SELECT id, text, cancelled_at, delivered_at FROM chat_outbox ORDER BY id",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(rows.len(), 5); // Four original deliveries and exactly one summary.
        assert!(rows[..2]
            .iter()
            .all(|row| row.2.is_none() && row.3.is_none()));
        assert!(rows[2..4]
            .iter()
            .all(|row| row.2.as_deref() == Some(now.to_rfc3339().as_str()) && row.3.is_none()));
        assert!(rows[4].2.is_none() && rows[4].3.is_none());
        let obligations: Vec<(String, String, String)> =
            sqlx::query_as("SELECT id, state, updated_at FROM delivery_obligations ORDER BY id")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert_eq!(
            repair_orphaned_obligations(&pool, &session, now)
                .await
                .unwrap(),
            0
        );
        let after: Vec<(i64, String, Option<String>, Option<String>)> = sqlx::query_as(
            "SELECT id, text, cancelled_at, delivered_at FROM chat_outbox ORDER BY id",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(after, rows);
        let after: Vec<(String, String, String)> =
            sqlx::query_as("SELECT id, state, updated_at FROM delivery_obligations ORDER BY id")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert_eq!(after, obligations);
    }

    #[tokio::test]
    async fn identical_text_does_not_complete_another_reports_obligation() {
        // Given two distinct inbox items rendered as identical notification text.
        let pool = crate::storage::memory().await.unwrap();
        let text = "확인이 필요한 연락입니다.";
        let mut ids = Vec::new();
        for item in ["one", "two"] {
            let obligation = format!("{OBLIGATION_PREFIX}{item}");
            let report = crate::report_gate::Report::new(
                &obligation,
                "mail",
                format!("inbox:{item}"),
                crate::report_gate::Salience::Action,
                text,
            );
            ids.push(
                crate::report_gate::queue_delivery(
                    &pool,
                    "owner",
                    &report,
                    false,
                    text,
                    Some(&obligation),
                )
                .await
                .unwrap()
                .1
                .unwrap(),
            );
        }
        crate::chat::reply::mark_delivered(&pool, ids[0])
            .await
            .unwrap();

        // When only the first item's transport receipt is reconciled.
        assert_eq!(reconcile(&pool).await.unwrap(), 1);

        // Then the unsent item remains pending despite its identical rendered body.
        assert!(delivered(&pool, "one").await.unwrap());
        assert!(!delivered(&pool, "two").await.unwrap());
        let state: String =
            sqlx::query_scalar("SELECT state FROM delivery_obligations WHERE id = ?")
                .bind(format!("{OBLIGATION_PREFIX}two"))
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(state, "pending");
    }

    #[tokio::test]
    async fn an_owner_mail_item_is_alerted_once() {
        let pool = crate::storage::memory().await.unwrap();
        let now = Utc::now();
        sqlx::query(
            "INSERT INTO inbox_items(id, source, source_ref, author, title, snippet, received_at, link, raw_hash, collected_at)
             VALUES('mail-1','mail','ref','Ada','Quote','please sign, invoice 1234 due',?,?, 'h', ?)",
        )
        .bind(now.to_rfc3339())
        .bind("https://mail.example/x")
        .bind(now.to_rfc3339())
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO inbox_decisions(item_id, class, reason, status, decided_at) VALUES('mail-1','owner','needs you','open',?)",
        )
        .bind(now.to_rfc3339())
        .execute(&pool)
        .await
        .unwrap();
        assert_eq!(sweep(&pool, "owner-dm", now).await.unwrap(), 1);
        assert!(
            !delivered(&pool, "mail-1").await.unwrap(),
            "no transport took it, so it is not delivered"
        );
        assert_eq!(sweep(&pool, "owner-dm", now).await.unwrap(), 0);
        sqlx::query("UPDATE chat_outbox SET delivered_at = 'x'")
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(reconcile(&pool).await.unwrap(), 1);
        assert!(delivered(&pool, "mail-1").await.unwrap());
        let text: String = sqlx::query_scalar("SELECT text FROM chat_outbox")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert!(text.contains("메일"));
        assert!(text.contains("Quote"));
    }

    #[test]
    fn a_mail_brief_adds_content_and_action_lines_under_the_subject() {
        let alert = PendingAlert {
            item_id: "mail:t1".into(),
            source: "mail".into(),
            author: Some("Ada <ada@x.example>".into()),
            title: Some("Quote".into()),
            snippet: "please sign".into(),
            link: Some("https://mail.example/t1".into()),
            ..Default::default()
        };
        let brief = crate::mail_brief::Brief {
            summary: "견적서에 서명을 요청합니다.".into(),
            action: Some("금요일까지 서명해 회신하세요.".into()),
        };
        assert_eq!(
            alert_text(&alert, Some(&brief)),
            "📬 [메일] Ada <ada@x.example> — Quote\nhttps://mail.example/t1\n내용: 견적서에 서명을 요청합니다.\n요청: 금요일까지 서명해 회신하세요."
        );
        assert_eq!(alert_text(&alert, None), alert_line(&alert));
        let nothing = crate::mail_brief::Brief {
            action: None,
            ..brief
        };
        assert_eq!(
            alert_text(&alert, Some(&nothing)),
            "📬 [메일] Ada <ada@x.example> — Quote\nhttps://mail.example/t1\n내용: 견적서에 서명을 요청합니다."
        );
    }

    #[test]
    fn an_english_owner_gets_english_labels() {
        crate::locale::with(crate::locale::OwnerLocale::english_utc(), || {
            let alert = PendingAlert {
                item_id: "kakao:9".into(),
                source: "kakao".into(),
                author: Some("Ann".into()),
                title: Some("Ann".into()),
                snippet: "Bring the straws".into(),
                link: None,
                room_type: Some("DirectChat".into()),
                ..Default::default()
            };
            assert_eq!(alert_line(&alert), "📬 [KakaoTalk] Ann — Bring the straws");
            assert_eq!(source_label("imessage"), "SMS");
            assert_eq!(source_label("mail"), "Mail");
            assert_eq!(
                alert_report(&alert, None, &no_rules()).body,
                "A KakaoTalk message that needs you"
            );
            let brief = crate::mail_brief::Brief {
                summary: "A quote.".into(),
                action: Some("Sign it.".into()),
            };
            assert!(
                alert_text(&alert, Some(&brief)).ends_with("\nSummary: A quote.\nAsks: Sign it.")
            );
        });
    }

    /// 2026-10-31: a kakao room named after its only member was alerted as
    /// "📬 [카톡] 여신님 — 여신님", with no message. The line is the message, never the name twice.
    #[test]
    fn a_chat_alert_shows_the_message_and_never_the_name_twice() {
        let alert = PendingAlert {
            item_id: "kakao:1".into(),
            source: "kakao".into(),
            author: Some("여신님😍".into()),
            title: Some("여신님😍".into()),
            snippet: "18페이지 내적부터 해주면 돼".into(),
            link: None,
            room_type: Some("DirectChat".into()),
            ..Default::default()
        };
        assert_eq!(
            alert_line(&alert),
            "📬 [카톡] 여신님😍 — 18페이지 내적부터 해주면 돼"
        );
        // A group room names the room and the sender; its title is not the message.
        let group = PendingAlert {
            title: Some("NESL 연말모임".into()),
            author: Some("강우용".into()),
            snippet: "저녁 만찬장은 어디인가요??".into(),
            ..alert.clone()
        };
        assert_eq!(
            alert_line(&group),
            "📬 [카톡] NESL 연말모임 · 강우용 — 저녁 만찬장은 어디인가요??"
        );
        for empty in [
            "",
            " 여신님😍 ",
            "[이모티콘]",
            "사진",
            "(사진)",
            "https://x.example/a.png",
        ] {
            let blank = PendingAlert {
                snippet: empty.into(),
                ..alert.clone()
            };
            assert_eq!(
                alert_report(&blank, None, &no_rules()).quote.as_deref(),
                Some(""),
                "{empty:?}"
            );
            assert_eq!(alert_line(&blank), "📬 [카톡] 여신님😍", "{empty:?}");
        }
    }

    /// A direct-chat KakaoTalk owner item decided at `at`, which arrived one hold earlier.
    async fn chat_item(
        pool: &SqlitePool,
        id: &str,
        thread: &str,
        snippet: &str,
        at: DateTime<Utc>,
    ) {
        sqlx::query(
            "INSERT INTO inbox_items(id, source, source_ref, thread_ref, author, title, snippet, received_at, link, raw_hash, collected_at, room_type)
             VALUES(?,'kakao',?,?,'여신님','여신님',?,?,NULL,'h',?,'DirectChat')",
        )
        .bind(id).bind(id).bind(thread).bind(snippet)
        .bind((at - Duration::minutes(KAKAO_HOLD_MINUTES)).to_rfc3339()).bind(at.to_rfc3339())
        .execute(pool).await.unwrap();
        sqlx::query(
            "INSERT INTO inbox_decisions(item_id, class, reason, status, decided_at) VALUES(?,'owner','needs you','open',?)",
        )
        .bind(id).bind(at.to_rfc3339())
        .execute(pool).await.unwrap();
    }

    async fn live_outbox(pool: &SqlitePool) -> Vec<String> {
        sqlx::query_scalar("SELECT text FROM chat_outbox WHERE cancelled_at IS NULL ORDER BY id")
            .fetch_all(pool)
            .await
            .unwrap()
    }

    /// 2026-10-31: one kakao conversation produced ten alerts within hours. Messages of a
    /// conversation inside the window join its unanswered alert; another conversation, an
    /// answered one, or a message after the window gets its own.
    #[tokio::test]
    async fn messages_of_one_conversation_join_its_recent_unanswered_alert() {
        let pool = crate::storage::memory().await.unwrap();
        let start = Utc::now() - Duration::minutes(90);
        chat_item(&pool, "k1", "room-a", "빨대 있으면 가져다주세요", start).await;
        assert_eq!(sweep(&pool, "owner-dm", start).await.unwrap(), 1);
        chat_item(
            &pool,
            "k2",
            "room-a",
            "[이모티콘]",
            start + Duration::minutes(2),
        )
        .await;
        chat_item(
            &pool,
            "k3",
            "room-a",
            "잠옷도 먼저 주세요",
            start + Duration::minutes(5),
        )
        .await;
        chat_item(
            &pool,
            "o1",
            "room-b",
            "다른 방 질문",
            start + Duration::minutes(5),
        )
        .await;
        assert_eq!(
            sweep(&pool, "owner-dm", start + Duration::minutes(6))
                .await
                .unwrap(),
            3
        );
        assert_eq!(
            live_outbox(&pool).await,
            vec![
                "📬 [카톡] 여신님 — 빨대 있으면 가져다주세요\n↳ 잠옷도 먼저 주세요".to_owned(),
                "📬 [카톡] 여신님 — 다른 방 질문".to_owned(),
            ]
        );
        // The owner answered room A in the room: its next message is a new alert.
        sqlx::query("UPDATE inbox_decisions SET status = 'done' WHERE item_id = 'k3'")
            .execute(&pool)
            .await
            .unwrap();
        chat_item(
            &pool,
            "k4",
            "room-a",
            "고마워요",
            start + Duration::minutes(10),
        )
        .await;
        assert_eq!(
            sweep(&pool, "owner-dm", start + Duration::minutes(10))
                .await
                .unwrap(),
            1
        );
        assert_eq!(live_outbox(&pool).await.len(), 3);
        // Outside the window a message is a new alert too.
        sqlx::query("UPDATE chat_outbox SET created_at = ?")
            .bind((Utc::now() - Duration::minutes(COALESCE_WINDOW_MINUTES + 1)).to_rfc3339())
            .execute(&pool)
            .await
            .unwrap();
        chat_item(
            &pool,
            "k5",
            "room-a",
            "언제 와요?",
            start + Duration::minutes(80),
        )
        .await;
        assert_eq!(sweep(&pool, "owner-dm", Utc::now()).await.unwrap(), 1);
        assert_eq!(live_outbox(&pool).await.len(), 4);
        // Every item of a joined alert is delivered with it; an unreadable one never is.
        sqlx::query("UPDATE chat_outbox SET delivered_at = 'x'")
            .execute(&pool)
            .await
            .unwrap();
        reconcile(&pool).await.unwrap();
        assert!(delivered(&pool, "k1").await.unwrap());
        assert!(delivered(&pool, "k3").await.unwrap());
        assert!(
            !delivered(&pool, "k2").await.unwrap(),
            "an unreadable message is not alerted"
        );
    }

    async fn owner_item(pool: &SqlitePool, id: &str, now: DateTime<Utc>) {
        sqlx::query(
            "INSERT INTO inbox_items(id, source, source_ref, author, title, snippet, received_at, link, raw_hash, collected_at)
             VALUES(?,'imessage',?,'Bob','','call me',?,NULL,'h',?)",
        )
        .bind(id)
        .bind(format!("ref-{id}"))
        .bind(now.to_rfc3339())
        .bind(now.to_rfc3339())
        .execute(pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO inbox_decisions(item_id, class, reason, status, decided_at) VALUES(?,'owner','needs you','open',?)",
        )
        .bind(id)
        .bind(now.to_rfc3339())
        .execute(pool)
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn a_hub_report_is_queued_with_its_alert_ref() {
        let pool = crate::storage::memory().await.unwrap();
        let report = crate::report_gate::Report::new(
            "rep-1",
            "cron",
            "cron:nightly",
            crate::report_gate::Salience::Action,
            "야간 백업이 실패했습니다. 디스크가 가득 찼습니다.",
        );
        // No transport: not posted, but its alert waits on the outbox row.
        assert!(!notify_report(&pool, "owner-dm", &report).await.unwrap());
        let row: (String, String, Option<String>) = sqlx::query_as(
            "SELECT source, alert_ref, topic_key FROM delivered_alerts WHERE channel = 'outbox'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(
            row,
            ("cron".into(), "rep-1".into(), Some("cron:nightly".into()))
        );
    }

    #[tokio::test]
    async fn an_alert_that_only_repeats_its_sender_is_empty() {
        let mut alert = PendingAlert {
            item_id: "kakao:1".into(),
            source: "kakao".into(),
            author: Some("여신님😍".into()),
            title: Some("여신님😍".into()),
            snippet: " 여신님😍 ".into(),
            link: None,
            room_type: Some("DirectChat".into()),
            ..Default::default()
        };
        let pool = crate::storage::memory().await.unwrap();
        assert_eq!(
            crate::report_gate::submit(&pool, &alert_report(&alert, None, &no_rules()))
                .await
                .unwrap(),
            crate::report_gate::Decision::Empty
        );
        alert.snippet = "빨대 있으면 가져다주세요".into();
        assert_eq!(
            alert_report(&alert, None, &no_rules()).quote.as_deref(),
            Some("빨대 있으면 가져다주세요")
        );
    }

    #[tokio::test]
    async fn alerts_queued_under_the_lead_lane_are_readdressed_and_reopened() {
        let pool = crate::storage::memory().await.unwrap();
        let now = Utc::now();
        owner_item(&pool, "im-2", now).await;
        // What the old build did: queue under "meta" and call it delivered.
        assert_eq!(sweep(&pool, "meta", now).await.unwrap(), 1);
        sqlx::query("UPDATE delivery_obligations SET state = 'delivered'")
            .execute(&pool)
            .await
            .unwrap();
        let owner = crate::chat::session::SessionKey::new(
            "slack",
            None::<String>,
            "CHOME",
            None::<String>,
            "UOWNER",
        );
        assert_eq!(
            repair_misrouted(&pool, &owner.storage_key(), now)
                .await
                .unwrap(),
            1
        );
        assert!(!delivered(&pool, "im-2").await.unwrap());
        let queued = crate::chat::reply::pending(&pool).await.unwrap();
        assert_eq!(queued.len(), 1);
        assert_eq!(queued[0].1, owner.storage_key());
        // A second repair finds nothing left to move.
        assert_eq!(
            repair_misrouted(&pool, &owner.storage_key(), now)
                .await
                .unwrap(),
            0
        );
    }

    #[tokio::test]
    async fn missing_full_disk_access_alerts_the_owner_once_per_binary() {
        let pool = crate::storage::memory().await.unwrap();
        let dir = std::env::temp_dir().join(format!("ferryx-fda-{}", std::process::id()));
        let marker = dir.join("hub").join("fda-dm");
        let outbox = || async {
            sqlx::query_scalar::<_, i64>(
                "SELECT COUNT(*) FROM chat_outbox WHERE session_key = 'slack:owner' AND text LIKE '%Full Disk Access%'",
            )
            .fetch_one(&pool)
            .await
            .unwrap()
        };
        assert!(
            !alert_missing_full_disk_access(&pool, "slack:owner", false, &marker, "a")
                .await
                .unwrap()
        );
        assert!(
            alert_missing_full_disk_access(&pool, "slack:owner", true, &marker, "a")
                .await
                .unwrap()
        );
        assert!(
            !alert_missing_full_disk_access(&pool, "slack:owner", true, &marker, "a")
                .await
                .unwrap()
        );
        assert_eq!(outbox().await, 1);
        // A rebuilt binary loses the grant, so it alerts again.
        assert!(
            alert_missing_full_disk_access(&pool, "slack:owner", true, &marker, "b")
                .await
                .unwrap()
        );
        assert_eq!(outbox().await, 2);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_bare_kakao_image_is_not_alerted_and_not_resubmitted() {
        let pool = crate::storage::memory().await.unwrap();
        let now = Utc::now();
        sqlx::query(
            "INSERT INTO inbox_items(id, source, source_ref, author, title, snippet, received_at, link, raw_hash, collected_at, room_type)
             VALUES('ka-1','kakao','ref','여신님','','[사진]',?,NULL,'h',?,'DirectChat')",
        )
        .bind((now - Duration::minutes(KAKAO_HOLD_MINUTES)).to_rfc3339())
        .bind(now.to_rfc3339())
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO inbox_decisions(item_id, class, reason, status, decided_at) VALUES('ka-1','owner','needs you','open',?)",
        )
        .bind(now.to_rfc3339())
        .execute(&pool)
        .await
        .unwrap();
        assert_eq!(sweep(&pool, "owner-dm", now).await.unwrap(), 1);
        assert_eq!(sweep(&pool, "owner-dm", now).await.unwrap(), 0);
        let queued: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM chat_outbox")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(queued, 0);
        let decision: String = sqlx::query_scalar("SELECT decision FROM report_suppressions")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(decision, "empty");
    }

    #[test]
    fn sender_only_title_uses_the_message_for_display_and_gate() {
        let alert = PendingAlert {
            item_id: "kakao:1".into(),
            source: "kakao".into(),
            author: Some("가족".into()),
            title: Some("가족".into()),
            snippet: "우산을 가져다 주세요".into(),
            link: None,
            room_type: Some("DirectChat".into()),
            ..Default::default()
        };
        assert!(alert_line(&alert).ends_with(&alert.snippet));
        assert_eq!(
            alert_report(&alert, None, &no_rules()).quote.as_deref(),
            Some(alert.snippet.as_str())
        );
        let image = PendingAlert {
            snippet: "[사진]".into(),
            ..alert
        };
        assert_eq!(
            crate::report_gate::decide(&alert_report(&image, None, &no_rules()), None, None, false),
            crate::report_gate::Decision::Empty
        );
    }
    /// A mail item as the mail watcher stores it: title is the subject, snippet the preview.
    async fn mail_item(
        pool: &SqlitePool,
        id: &str,
        author: &str,
        title: &str,
        snippet: &str,
        at: DateTime<Utc>,
    ) {
        sqlx::query(
            "INSERT INTO inbox_items(id, source, source_ref, author, title, snippet, received_at, link, raw_hash, collected_at)
             VALUES(?,'mail',?,?,?,?,?,NULL,'h',?)",
        )
        .bind(id)
        .bind(format!("ref-{id}"))
        .bind(author)
        .bind(title)
        .bind(snippet)
        .bind(at.to_rfc3339())
        .bind(at.to_rfc3339())
        .execute(pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO inbox_decisions(item_id, class, reason, status, decided_at) VALUES(?,'owner','needs you','open',?)",
        )
        .bind(id)
        .bind(at.to_rfc3339())
        .execute(pool)
        .await
        .unwrap();
    }

    /// 2026-12-02: 96 distinct mail subjects reached the owner DM verbatim, most of them receipts,
    /// sales and product news. A mail with nothing to do waits for the daily digest instead, and
    /// its obligation settles only once that digest line is actually delivered.
    #[tokio::test]
    async fn a_low_value_mail_waits_for_the_digest_instead_of_the_owner_dm() {
        let pool = crate::storage::memory().await.unwrap();
        let now = Utc::now();
        mail_item(
            &pool,
            "mail-low",
            "Deals",
            "Weekend sale",
            "50% off everything",
            now,
        )
        .await;
        assert_eq!(sweep(&pool, "owner-dm", now).await.unwrap(), 1);
        assert!(
            live_outbox(&pool).await.is_empty(),
            "no DM line for a mail with nothing to do"
        );
        let decision: String = sqlx::query_scalar("SELECT decision FROM report_suppressions")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(decision, "digest");
        let waiting: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM report_digest_pending")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(waiting, 1);
        assert!(
            !delivered(&pool, "mail-low").await.unwrap(),
            "the digest line is still owed"
        );
        let at = crate::report_gate::next_digest_slot(now);
        let id = crate::report_gate::queue_digest(&pool, "owner-dm", at)
            .await
            .unwrap()
            .unwrap();
        let text: String = sqlx::query_scalar("SELECT text FROM chat_outbox WHERE id = ?")
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert!(text.contains("Weekend sale"), "{text}");
        assert!(!delivered(&pool, "mail-low").await.unwrap());
        sqlx::query("UPDATE chat_outbox SET delivered_at = 'x' WHERE id = ?")
            .bind(id)
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(reconcile(&pool).await.unwrap(), 1);
        assert!(delivered(&pool, "mail-low").await.unwrap());
    }

    #[tokio::test]
    async fn an_account_critical_mail_still_pages_the_owner() {
        let pool = crate::storage::memory().await.unwrap();
        let now = Utc::now();
        mail_item(
            &pool,
            "mail-sec",
            "Bank",
            "Security alert",
            "A new sign-in from Seoul",
            now,
        )
        .await;
        assert_eq!(sweep(&pool, "owner-dm", now).await.unwrap(), 1);
        assert_eq!(live_outbox(&pool).await.len(), 1);
        let decision: String = sqlx::query_scalar("SELECT decision FROM report_suppressions")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(decision, "sent");
    }

    /// The subject alone is noise; an action the brief read from the mail is what makes a page.
    #[tokio::test]
    async fn a_mail_brief_with_an_action_keeps_the_mail_a_live_alert() {
        let alert = PendingAlert {
            item_id: "mail:act".into(),
            source: "mail".into(),
            author: Some("Recruiter".into()),
            title: Some("Quick call?".into()),
            snippet: "Are you free this week?".into(),
            link: None,
            ..Default::default()
        };
        let brief = crate::mail_brief::Brief {
            summary: "A recruiter asks for a call.".into(),
            action: Some("Reply with a time.".into()),
        };
        assert_eq!(
            alert_salience(&alert, None, &no_rules()),
            crate::report_gate::Salience::Fyi
        );
        assert_eq!(
            alert_salience(&alert, Some(&brief), &no_rules()),
            crate::report_gate::Salience::Action
        );
        let pool = crate::storage::memory().await.unwrap();
        let (decision, outbox) = crate::report_gate::queue_delivery(
            &pool,
            "owner-dm",
            &alert_report(&alert, Some(&brief), &no_rules()),
            false,
            &alert_text(&alert, Some(&brief)),
            Some(&format!("{OBLIGATION_PREFIX}mail:act")),
        )
        .await
        .unwrap();
        assert_eq!(decision, crate::report_gate::Decision::Sent);
        assert!(outbox.is_some());
        assert_eq!(
            reconcile(&pool).await.unwrap(),
            0,
            "nothing was delivered yet"
        );
    }

    /// A person writing to the owner is never folded into a digest.
    #[tokio::test]
    async fn a_message_from_a_person_is_never_folded_into_a_digest() {
        let pool = crate::storage::memory().await.unwrap();
        let now = Utc::now();
        owner_item(&pool, "im-p", now).await;
        assert_eq!(sweep(&pool, "owner-dm", now).await.unwrap(), 1);
        assert_eq!(live_outbox(&pool).await.len(), 1);
        let decision: String = sqlx::query_scalar("SELECT decision FROM report_suppressions")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(decision, "sent");
    }

    fn kakao(room_type: Option<&str>, snippet: &str) -> PendingAlert {
        PendingAlert {
            item_id: "kakao:3991252053365784577".into(),
            source: "kakao".into(),
            source_ref: "3991252053365784577".into(),
            author: Some("Ada".into()),
            title: Some("Room".into()),
            snippet: snippet.into(),
            room_type: room_type.map(str::to_owned),
            ..Default::default()
        }
    }

    fn owner_named() -> crate::inbox_prefilter::PrefilterRules {
        crate::inbox_prefilter::PrefilterRules {
            owner_kakao_name: "Indo".into(),
            owner_kakao_authors: vec!["윤인도".into()],
            ..Default::default()
        }
    }

    /// GAP-6: only a direct chat, or a group chat that names the owner, is a live KakaoTalk
    /// alert; every other room type, known or not, goes to the digest.
    #[test]
    fn a_kakao_alert_is_action_only_for_a_direct_or_owner_named_group_chat() {
        use crate::report_gate::Salience::{Action, Fyi};
        let rules = owner_named();
        assert_eq!(
            alert_salience(&kakao(Some("DirectChat"), "점심 먹었어?"), None, &rules),
            Action
        );
        assert_eq!(
            alert_salience(&kakao(Some("MultiChat"), "다들 점심 먹었어?"), None, &rules),
            Fyi
        );
        assert_eq!(
            alert_salience(
                &kakao(Some("MultiChat"), "윤인도님 확인 부탁해요"),
                None,
                &rules
            ),
            Action
        );
        assert_eq!(
            alert_salience(&kakao(Some("MultiChat"), "ask indo first"), None, &rules),
            Action
        );
        assert_eq!(
            alert_salience(&kakao(Some("MultiChat"), "Indo, 확인해 줘"), None, &rules),
            Action
        );
        assert_eq!(
            alert_salience(&kakao(Some("MultiChat"), "close the window"), None, &rules),
            Fyi,
            "ASCII names match whole words"
        );
        assert_eq!(
            alert_salience(&kakao(Some("MultiChat"), "indonesia trip"), None, &rules),
            Fyi
        );
        assert_eq!(
            alert_salience(
                &kakao(Some("MultiChat"), "윤인도님 확인 부탁해요"),
                None,
                &no_rules()
            ),
            Fyi,
            "no configured owner name names no one"
        );
        for other in [
            Some("OM"),
            Some("OD"),
            Some("PlusChat"),
            Some("MemoChat"),
            Some(""),
            None,
        ] {
            assert_eq!(
                alert_salience(&kakao(other, "윤인도님 확인 부탁해요"), None, &rules),
                Fyi,
                "{other:?}"
            );
        }
    }

    #[test]
    fn a_person_on_any_other_chat_source_is_action() {
        for source in ["imessage", "slack", "discord", "telegram"] {
            let alert = PendingAlert {
                source: source.into(),
                snippet: "call me".into(),
                ..Default::default()
            };
            assert_eq!(
                alert_salience(&alert, None, &owner_named()),
                crate::report_gate::Salience::Action,
                "{source}"
            );
        }
    }

    /// A message the owner already read in KakaoTalk goes to the digest; the ids compare as
    /// unsigned integers, and an unreadable read id fails safe to telling the owner.
    #[test]
    fn a_kakao_message_read_in_the_app_is_fyi_and_an_unreadable_read_id_stays_action() {
        use crate::report_gate::Salience::{Action, Fyi};
        let direct = |read: Option<&str>| PendingAlert {
            last_read_log_id: read.map(str::to_owned),
            ..kakao(Some("DirectChat"), "점심 먹었어?")
        };
        assert_eq!(
            alert_salience(&direct(Some("3991252053365784577")), None, &no_rules()),
            Fyi
        );
        assert_eq!(
            alert_salience(&direct(Some("3991252053365784578")), None, &no_rules()),
            Fyi
        );
        assert_eq!(
            alert_salience(&direct(Some("3991252053365784576")), None, &no_rules()),
            Action
        );
        // Text order would call "999" newer than the message; as integers it is older.
        assert_eq!(
            alert_salience(&direct(Some("999")), None, &no_rules()),
            Action
        );
        for unreadable in [
            None,
            Some(""),
            Some("log-1"),
            Some("-1"),
            Some("99999999999999999999999"),
        ] {
            assert_eq!(
                alert_salience(&direct(unreadable), None, &no_rules()),
                Action,
                "{unreadable:?}"
            );
        }
        let odd_ref = PendingAlert {
            source_ref: "m9".into(),
            ..direct(Some("3991252053365784578"))
        };
        assert_eq!(alert_salience(&odd_ref, None, &no_rules()), Action);
    }

    /// A KakaoTalk owner item waits [`KAKAO_HOLD_MINUTES`] after it arrived; the read check runs
    /// when it is swept, so a message the owner read in the meantime reaches only the digest.
    #[tokio::test]
    async fn a_kakao_alert_is_held_fifteen_minutes_and_read_in_time_goes_to_the_digest() {
        assert_eq!(KAKAO_HOLD_MINUTES, 15);
        let pool = crate::storage::memory().await.unwrap();
        let arrived = Utc::now() - Duration::minutes(5);
        for (id, room) in [("101", "room-read"), ("201", "room-unread")] {
            sqlx::query(
                "INSERT INTO inbox_items(id, source, source_ref, thread_ref, author, title, snippet, received_at, raw_hash, collected_at, room_type)
                 VALUES(?, 'kakao', ?, ?, 'Ada', 'Ada', '내일 시간 돼?', ?, 'h', ?, 'DirectChat')",
            )
            .bind(format!("kakao:{id}")).bind(id).bind(room)
            .bind(arrived.to_rfc3339()).bind(arrived.to_rfc3339())
            .execute(&pool).await.unwrap();
            sqlx::query(
                "INSERT INTO inbox_decisions(item_id, class, reason, status, decided_at) VALUES(?, 'owner', 'needs you', 'open', ?)",
            )
            .bind(format!("kakao:{id}")).bind(arrived.to_rfc3339())
            .execute(&pool).await.unwrap();
        }
        let before_hold = arrived + Duration::minutes(KAKAO_HOLD_MINUTES - 1);
        assert!(
            pending_alerts(&pool, before_hold).await.unwrap().is_empty(),
            "held for 15 minutes"
        );
        assert_eq!(sweep(&pool, "owner-dm", before_hold).await.unwrap(), 0);
        // Meanwhile the owner reads one room in KakaoTalk.
        sqlx::query(
            "INSERT INTO kakao_room_reads(room_id, last_read_log_id, unread_count, updated_at)
             VALUES('room-read', '150', 0, 'now'), ('room-unread', '50', 1, 'now')",
        )
        .execute(&pool)
        .await
        .unwrap();
        let after_hold = arrived + Duration::minutes(KAKAO_HOLD_MINUTES);
        let due = pending_alerts(&pool, after_hold).await.unwrap();
        assert_eq!(due.len(), 2);
        assert_eq!(
            due.iter()
                .find(|a| a.item_id == "kakao:101")
                .unwrap()
                .last_read_log_id
                .as_deref(),
            Some("150")
        );
        assert_eq!(sweep(&pool, "owner-dm", after_hold).await.unwrap(), 2);
        assert_eq!(
            live_outbox(&pool).await,
            vec!["📬 [카톡] Ada — 내일 시간 돼?".to_owned()]
        );
        let decisions: Vec<(String, String)> = sqlx::query_as(
            "SELECT report_id, decision FROM report_suppressions ORDER BY report_id",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(
            decisions,
            vec![
                (format!("{OBLIGATION_PREFIX}kakao:101"), "digest".to_owned()),
                (format!("{OBLIGATION_PREFIX}kakao:201"), "sent".to_owned()),
            ]
        );
        // Other sources are not held.
        owner_item(&pool, "im-now", after_hold).await;
        assert_eq!(pending_alerts(&pool, after_hold).await.unwrap().len(), 1);
    }

    /// An alert queued while unread, then read in KakaoTalk before any transport took it, is
    /// re-issued as a digest item: its undelivered line is cancelled and the obligation waits
    /// for the digest line.
    #[tokio::test]
    async fn a_queued_kakao_alert_read_before_delivery_is_reissued_to_the_digest() {
        let pool = crate::storage::memory().await.unwrap();
        let now = Utc::now();
        chat_item(&pool, "300", "room-r", "내일 시간 돼?", now).await;
        assert_eq!(sweep(&pool, "owner-dm", now).await.unwrap(), 1);
        let old: (i64, String) = sqlx::query_as("SELECT o.id, d.report_id FROM chat_outbox o JOIN report_delivery_parts p ON p.outbox_id = o.id JOIN delivery_obligations d ON d.report_id = p.report_id")
            .fetch_one(&pool).await.unwrap();
        sqlx::query("INSERT INTO kakao_room_reads(room_id, last_read_log_id, unread_count, updated_at) VALUES('room-r', '300', 0, 'now')")
            .execute(&pool).await.unwrap();
        let alerts = reissuable_alerts(&pool, now).await.unwrap();
        assert_eq!(alerts.len(), 1);
        let report = alert_report(&alerts[0], None, &no_rules());
        assert_eq!(report.salience, crate::report_gate::Salience::Fyi);
        let obligation = format!("{OBLIGATION_PREFIX}300");
        let id = reissue(
            &pool,
            "owner-dm",
            &obligation,
            &report,
            &alert_text(&alerts[0], None),
        )
        .await
        .unwrap()
        .unwrap();
        assert_ne!(id, old.1);
        assert!(
            live_outbox(&pool).await.is_empty(),
            "the undelivered line is cancelled"
        );
        let (linked, state): (String, String) =
            sqlx::query_as("SELECT report_id, state FROM delivery_obligations WHERE id = ?")
                .bind(&obligation)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!((linked.as_str(), state.as_str()), (id.as_str(), "pending"));
        let waiting: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM report_digest_pending WHERE report_id = ?")
                .bind(&id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(waiting, 1);
    }

    /// An urgent KakaoTalk alert the owner read in the app before delivery is re-issued to the
    /// digest like any other read message; an unread urgent group message still alerts.
    #[tokio::test]
    async fn an_urgent_kakao_alert_read_in_the_app_is_not_realerted() {
        let pool = crate::storage::memory().await.unwrap();
        let now = Utc::now();
        chat_item(&pool, "400", "room-u", "urgent-fixture", now).await;
        sqlx::query("UPDATE inbox_decisions SET urgent = 1 WHERE item_id = '400'")
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(sweep(&pool, "owner-dm", now).await.unwrap(), 1);
        assert_eq!(live_outbox(&pool).await.len(), 1);
        sqlx::query(
            "INSERT INTO kakao_room_reads(room_id, last_read_log_id, unread_count, updated_at)
             VALUES('room-u', '400', 0, 'now')",
        )
        .execute(&pool)
        .await
        .unwrap();
        let alerts = reissuable_alerts(&pool, now).await.unwrap();
        assert_eq!(alerts.len(), 1);
        assert!(alerts[0].urgent);
        let report = alert_report(&alerts[0], None, &no_rules());
        assert_eq!(report.salience, crate::report_gate::Salience::Fyi);
        let obligation = format!("{OBLIGATION_PREFIX}400");
        let text = alert_text(&alerts[0], None);
        reissue(&pool, "owner-dm", &obligation, &report, &text)
            .await
            .unwrap();
        assert!(
            live_outbox(&pool).await.is_empty(),
            "the read urgent line is not sent"
        );

        let group = PendingAlert {
            item_id: "kakao:g".into(),
            source: "kakao".into(),
            source_ref: "500".into(),
            snippet: "urgent-fixture".into(),
            room_type: Some("MultiChat".into()),
            urgent: true,
            ..Default::default()
        };
        let salience = alert_salience(&group, None, &no_rules());
        assert_eq!(salience, crate::report_gate::Salience::Action);
        let read = PendingAlert {
            last_read_log_id: Some("500".into()),
            ..group
        };
        let salience = alert_salience(&read, None, &no_rules());
        assert_eq!(salience, crate::report_gate::Salience::Fyi);
    }

    async fn explain_details(pool: &SqlitePool, sql: &str) -> Vec<String> {
        sqlx::query_as::<_, (i64, i64, i64, String)>(&format!("EXPLAIN QUERY PLAN {sql}"))
            .fetch_all(pool)
            .await
            .unwrap()
            .into_iter()
            .map(|(_, _, _, detail)| detail)
            .collect()
    }

    fn assert_no_full_scan(label: &str, plan: &[String]) {
        assert!(
            plan.iter()
                .all(|line| !line.starts_with("SCAN ") || line.starts_with("SCAN CONSTANT ROW")),
            "{label} unexpectedly performed a full-table SCAN: {plan:?}"
        );
    }

    #[tokio::test]
    async fn sql_0961_accepts_literal_now_and_uses_indexes_without_full_scans() {
        let pool = crate::storage::memory().await.unwrap();
        // Verify literal 'now' inserts succeed across every indexed timestamp column.
        sqlx::query(
            "INSERT INTO chat_outbox(session_key, platform, text, created_at, posted_channel, posted_ts)
             VALUES('s', 'slack', 't', 'now', 'C1', '1.1')",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO delivery_obligations(id, state, body, updated_at, report_id)
             VALUES('obl:owner-alert:now', 'pending', 't', 'now', 'r-now')",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO supervisor_model_calls(cause, role, prompt_bytes, outcome, ms, created_at)
             VALUES('test', 'decision', 1, 'ok', 1, 'now')",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO lane_events(lane_key, lead_session_key, kind, body, created_at, release_at, delivery_reason)
             VALUES(NULL, 's', 'owner_reply_failed', 'b', 'now', 'now', 'guest_resume_pending')",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO outbound_sent(platform, channel, thread, sent_at)
             VALUES('slack', 'C1', NULL, 'now')",
        )
        .execute(&pool)
        .await
        .unwrap();

        let checks = [
            (
                "reconcile",
                "UPDATE delivery_obligations SET state = 'delivered', updated_at = '2026-12-30T00:00:00+00:00'
                 WHERE id >= 'obl:owner-alert:' AND id < 'obl:owner-alert;' AND state = 'pending'
                   AND ((delivery_obligations.report_id IS NOT NULL AND EXISTS (
                           SELECT 1 FROM report_delivery_parts p JOIN chat_outbox o ON o.id = p.outbox_id
                           WHERE p.report_id = delivery_obligations.report_id
                             AND o.delivered_at IS NOT NULL AND o.cancelled_at IS NULL))
                        OR (delivery_obligations.report_id IS NULL AND EXISTS (
                           SELECT 1 FROM chat_outbox o
                           WHERE o.text = delivery_obligations.body
                             AND o.delivered_at IS NOT NULL AND o.cancelled_at IS NULL)))",
            ),
            (
                "repair_orphaned_settle",
                "UPDATE delivery_obligations SET state = 'suppressed', updated_at = '2026-12-30T00:00:00+00:00'
                 WHERE state = 'pending' AND id >= 'obl:owner-alert:' AND id < 'obl:owner-alert;'
                   AND NOT EXISTS (SELECT 1 FROM report_digest_pending g WHERE g.report_id = delivery_obligations.report_id)
                   AND NOT ((delivery_obligations.report_id IS NOT NULL AND EXISTS (
                               SELECT 1 FROM report_delivery_parts p JOIN chat_outbox o ON o.id = p.outbox_id
                               WHERE p.report_id = delivery_obligations.report_id
                                 AND (o.delivered_at IS NOT NULL OR o.cancelled_at IS NULL)))
                            OR (delivery_obligations.report_id IS NULL AND EXISTS (
                               SELECT 1 FROM chat_outbox o
                               WHERE o.text = delivery_obligations.body
                                 AND (o.delivered_at IS NOT NULL OR o.cancelled_at IS NULL))))",
            ),
            (
                "recent_identical",
                "SELECT EXISTS(SELECT 1 FROM chat_outbox
                  WHERE session_key = 's' AND text = 't'
                    AND cancelled_at IS NULL AND created_at >= '2026-12-30T00:00:00+00:00')",
            ),
            (
                "role_health_last_ok",
                "SELECT created_at FROM supervisor_model_calls
                  WHERE role = 'decision' AND outcome = 'ok'
                  ORDER BY created_at DESC, id DESC LIMIT 1",
            ),
            (
                "role_health_failures",
                "SELECT COUNT(*), MIN(created_at) FROM supervisor_model_calls
                  WHERE role = 'decision' AND created_at > '2026-12-09T08:00:00+00:00'
                    AND outcome <> 'ok' AND outcome NOT IN ('cancelled','MHC_CANCELLED')",
            ),
            (
                "action_proposals_active",
                "SELECT id FROM action_proposals
                  WHERE state IN ('pending', 'approved', 'auto_allowed') ORDER BY id",
            ),
            (
                "outbound_sent_prune",
                "DELETE FROM outbound_sent WHERE sent_at <= '2026-12-30T00:00:00+00:00'",
            ),
        ];
        for (label, sql) in checks {
            let plan = explain_details(&pool, sql).await;
            assert_no_full_scan(label, &plan);
        }
    }

    #[tokio::test]
    async fn reconcile_and_repair_orphaned_preserve_legacy_modern_and_digest_obligations() {
        let pool = crate::storage::memory().await.unwrap();
        let now = Utc::now();
        let stamp = now.to_rfc3339();
        let mut tx = pool.begin_write().await.unwrap();
        for i in 0..500 {
            sqlx::query(
                "INSERT INTO chat_outbox(session_key, platform, text, created_at, delivered_at)
                 VALUES('owner-dm', 'slack', ?, ?, ?)",
            )
            .bind(format!("noise-{i}"))
            .bind(&stamp)
            .bind(&stamp)
            .execute(&mut *tx)
            .await
            .unwrap();
        }
        // Modern obligation linked via report_delivery_parts to a delivered outbox row.
        let modern_outbox: i64 = sqlx::query_scalar(
            "INSERT INTO chat_outbox(session_key, platform, text, created_at, delivered_at)
             VALUES('owner-dm', 'slack', 'modern-body', ?, ?) RETURNING id",
        )
        .bind(&stamp)
        .bind(&stamp)
        .fetch_one(&mut *tx)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO report_delivery_parts(outbox_id, report_id, report_json)
             VALUES(?, 'rep-modern', '{}')",
        )
        .bind(modern_outbox)
        .execute(&mut *tx)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO delivery_obligations(id, state, body, updated_at, report_id)
             VALUES('obl:owner-alert:modern', 'pending', 'modern-body', ?, 'rep-modern')",
        )
        .bind(&stamp)
        .execute(&mut *tx)
        .await
        .unwrap();

        // Legacy obligation (report_id IS NULL) matched by text.
        sqlx::query(
            "INSERT INTO chat_outbox(session_key, platform, text, created_at, delivered_at)
             VALUES('owner-dm', 'slack', 'legacy-body', ?, ?)",
        )
        .bind(&stamp)
        .bind(&stamp)
        .execute(&mut *tx)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO delivery_obligations(id, state, body, updated_at, report_id)
             VALUES('obl:owner-alert:legacy', 'pending', 'legacy-body', ?, NULL)",
        )
        .bind(&stamp)
        .execute(&mut *tx)
        .await
        .unwrap();

        // Digest-pending obligation (must NOT be suppressed as orphaned).
        sqlx::query(
            "INSERT INTO report_digest_pending(topic_key, report_id, source, body, state_hash, created_at)
             VALUES('topic:digest', 'rep-digest', 'mail', 'digest-body', 'h', ?)",
        )
        .bind(&stamp)
        .execute(&mut *tx)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO delivery_obligations(id, state, body, updated_at, report_id)
             VALUES('obl:owner-alert:digest', 'pending', 'digest-body', ?, 'rep-digest')",
        )
        .bind(&stamp)
        .execute(&mut *tx)
        .await
        .unwrap();

        // Truly orphaned obligation (no outbox row, not in digest).
        sqlx::query(
            "INSERT INTO delivery_obligations(id, state, body, updated_at, report_id)
             VALUES('obl:owner-alert:orphan', 'pending', 'orphan-body', ?, 'rep-orphan')",
        )
        .bind(&stamp)
        .execute(&mut *tx)
        .await
        .unwrap();
        tx.commit().await.unwrap();

        assert_eq!(reconcile(&pool).await.unwrap(), 2);
        assert_eq!(
            repair_orphaned_obligations(&pool, "owner-dm", now)
                .await
                .unwrap(),
            1
        );

        let states: Vec<(String, String)> = sqlx::query_as(
            "SELECT id, state FROM delivery_obligations WHERE id >= ? AND id < ? ORDER BY id",
        )
        .bind(OBLIGATION_PREFIX)
        .bind(OBLIGATION_PREFIX_END)
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(
            states,
            vec![
                ("obl:owner-alert:digest".to_owned(), "pending".to_owned()),
                ("obl:owner-alert:legacy".to_owned(), "delivered".to_owned()),
                ("obl:owner-alert:modern".to_owned(), "delivered".to_owned()),
                ("obl:owner-alert:orphan".to_owned(), "suppressed".to_owned()),
            ]
        );
    }

    #[tokio::test]
    #[ignore = "10WH benchmark"]
    #[allow(clippy::print_stdout)]
    async fn bench_10wh_owner_alert_and_role_health() {
        let pool = crate::storage::memory().await.unwrap();
        let now = Utc::now();
        let stamp = now.to_rfc3339();
        let mut tx = pool.begin_write().await.unwrap();
        for i in 0..5_000_i64 {
            let outbox_id: i64 = sqlx::query_scalar(
                "INSERT INTO chat_outbox(session_key, platform, text, created_at, delivered_at)
                 VALUES('owner-dm', 'slack', ?, ?, ?) RETURNING id",
            )
            .bind(format!("alert-body-{i}"))
            .bind(&stamp)
            .bind(&stamp)
            .fetch_one(&mut *tx)
            .await
            .unwrap();
            sqlx::query(
                "INSERT INTO report_delivery_parts(outbox_id, report_id, report_json)
                 VALUES(?, ?, '{}')",
            )
            .bind(outbox_id)
            .bind(format!("rep-{i}"))
            .execute(&mut *tx)
            .await
            .unwrap();
            if i < 2_000 {
                let state = if i < 50 { "pending" } else { "delivered" };
                sqlx::query(
                    "INSERT INTO delivery_obligations(id, state, body, updated_at, report_id)
                     VALUES(?, ?, ?, ?, ?)",
                )
                .bind(format!("{OBLIGATION_PREFIX}{i}"))
                .bind(state)
                .bind(format!("alert-body-{i}"))
                .bind(&stamp)
                .bind(format!("rep-{i}"))
                .execute(&mut *tx)
                .await
                .unwrap();
            }
        }
        for i in 0..10_000_i64 {
            let role_name = crate::supervisor::role_health::ROLES[(i as usize) % 4];
            let ts = (now - Duration::seconds(10_000 - i)).to_rfc3339();
            sqlx::query(
                "INSERT INTO supervisor_model_calls(cause, role, prompt_bytes, outcome, ms, created_at)
                 VALUES('bench', ?, 128, 'ok', 10, ?)",
            )
            .bind(role_name)
            .bind(ts)
            .execute(&mut *tx)
            .await
            .unwrap();
        }
        tx.commit().await.unwrap();

        let t0 = std::time::Instant::now();
        let reconciled = reconcile(&pool).await.unwrap();
        let reconcile_us = t0.elapsed().as_micros();

        let t1 = std::time::Instant::now();
        let settled = repair_orphaned_obligations(&pool, "owner-dm", now)
            .await
            .unwrap();
        let repair_us = t1.elapsed().as_micros();

        let t2 = std::time::Instant::now();
        let recent = crate::report_gate::recent_identical(
            &pool,
            "owner-dm",
            "alert-body-4999",
            Duration::minutes(10),
        )
        .await
        .unwrap();
        let recent_us = t2.elapsed().as_micros();

        let t3 = std::time::Instant::now();
        let all_roles = crate::supervisor::role_health::roles(&pool).await.unwrap();
        let roles_us = t3.elapsed().as_micros();

        assert_eq!(reconciled, 50);
        assert_eq!(settled, 0);
        assert!(recent);
        assert_eq!(all_roles.len(), 4);
        println!(
            "10WH_BENCH hub_policy reconcile_us={reconcile_us} repair_orphaned_us={repair_us} recent_identical_us={recent_us} role_health_roles_us={roles_us}"
        );
    }
}
