//! Owner-intent nudge gate. Quiet hours, spacing, the daily wake cap, and the
//! strict decision JSON are the gateway's rules. A model turn runs only after
//! `next_due` says the generation is armed; this module does not poll.
//! Quiet hours and the day boundary are in the owner's time zone ([`crate::locale`]).
use async_trait::async_trait;
use chrono::{DateTime, TimeDelta, Utc};
use serde::{Deserialize, Serialize};
use sqlx::SqlitePool;

use crate::error::{HubError, Result};

const SPACING: TimeDelta = TimeDelta::minutes(30);

/// The cause its model turn is recorded under.
pub(crate) const CAUSE: &str = "kibitzer";

/// Quiet hours are owner-local hours `[quiet_start, quiet_end)`.
#[derive(Debug, Clone, Copy)]
pub struct NudgeClock {
    pub quiet_start: u32,
    pub quiet_end: u32,
}

impl Default for NudgeClock {
    fn default() -> Self {
        Self {
            quiet_start: 0,
            quiet_end: 8,
        }
    }
}

impl NudgeClock {
    /// Whether `now` falls in the owner-local quiet hours.
    pub fn is_quiet(self, now: DateTime<Utc>) -> bool {
        let hour = crate::locale::current().local_hour(now);
        if self.quiet_start <= self.quiet_end {
            (self.quiet_start..self.quiet_end).contains(&hour)
        } else {
            hour >= self.quiet_start || hour < self.quiet_end
        }
    }

    pub fn allows(self, now: DateTime<Utc>, last_nudge: Option<DateTime<Utc>>) -> bool {
        if self.is_quiet(now) {
            return false;
        }
        match last_nudge {
            Some(last) => now.signed_duration_since(last) >= SPACING,
            None => true,
        }
    }
}

/// Records a nudge when the clock allows one. The caller invokes this from an idle
/// agent event, not from a timer.
pub fn take_nudge(clock: NudgeClock, now: DateTime<Utc>, last: &mut Option<DateTime<Utc>>) -> bool {
    if clock.allows(now, *last) {
        *last = Some(now);
        true
    } else {
        false
    }
}

pub fn take_nudge_now(last: &mut Option<DateTime<Utc>>) -> bool {
    take_nudge(NudgeClock::default(), Utc::now(), last)
}

#[derive(Debug, Clone, Copy)]
pub struct ArmState {
    pub generation: i64,
    pub consumed: i64,
    pub admitted: Option<DateTime<Utc>>,
    pub wakes_today: i64,
    pub enabled: bool,
}

/// `None` means unarmed. No timer is installed in that state.
pub fn next_due(now: DateTime<Utc>, state: &ArmState) -> Option<DateTime<Utc>> {
    if !state.enabled || state.generation == state.consumed {
        return None;
    }
    let mut due = now;
    if let Some(last) = state.admitted {
        due = due.max(last + SPACING);
    }
    if state.wakes_today >= 6 {
        due = due.max(day_start(now) + TimeDelta::days(1));
    }
    let quiet_end = NudgeClock::default().quiet_end;
    if crate::locale::current().local_hour(due) < quiet_end {
        due = day_start(due) + TimeDelta::hours(i64::from(quiet_end));
    }
    Some(due)
}

/// The UTC instant the owner's local day containing `now` began.
fn day_start(now: DateTime<Utc>) -> DateTime<Utc> {
    let locale = crate::locale::current();
    locale.day_start(locale.local_date(now))
}

#[derive(Debug, Serialize, PartialEq, Eq)]
#[serde(transparent)]
pub struct TargetLane(pub Option<String>);

impl<'de> Deserialize<'de> for TargetLane {
    fn deserialize<D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Self, D::Error> {
        let value = serde_json::Value::deserialize(deserializer)?;
        serde_json::from_value(value)
            .map(Self)
            .map_err(serde::de::Error::custom)
    }
}

#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Decision {
    pub wake: bool,
    pub reason: String,
    pub suggested: String,
    pub target_lane: TargetLane,
}

pub fn parse_decision(raw: &str) -> std::result::Result<Decision, serde_json::Error> {
    serde_json::from_str(strip_code_fence(raw.trim()))
}

fn strip_code_fence(text: &str) -> &str {
    let Some(inner) = text
        .strip_prefix("```")
        .and_then(|text| text.strip_suffix("```"))
    else {
        return text;
    };
    let inner = inner.strip_prefix("json").unwrap_or(inner);
    inner.trim()
}

pub async fn ensure_schema(pool: &SqlitePool) -> Result<()> {
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS kibitzer_state (
            lead TEXT PRIMARY KEY,
            generation INTEGER NOT NULL DEFAULT 0,
            consumed INTEGER NOT NULL DEFAULT 0,
            admitted_ms INTEGER
        )",
    )
    .execute(pool)
    .await?;
    sqlx::query(
        "CREATE TRIGGER IF NOT EXISTS kibitzer_inbox_insert AFTER INSERT ON inbox_items
         BEGIN UPDATE kibitzer_state SET generation = generation + 1; END",
    )
    .execute(pool)
    .await?;
    sqlx::query(
        "CREATE TRIGGER IF NOT EXISTS kibitzer_lane_insert AFTER INSERT ON lane_events
         WHEN NEW.kind IN ('blocked','question','stale','not_done','cron_problem')
         BEGIN UPDATE kibitzer_state SET generation = generation + 1
           WHERE lead = NEW.lead_session_key OR NEW.kind = 'cron_problem'; END",
    )
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn ensure_lead(pool: &SqlitePool, lead: &str) -> Result<()> {
    sqlx::query("INSERT INTO kibitzer_state(lead) VALUES (?) ON CONFLICT DO NOTHING")
        .bind(lead)
        .execute(pool)
        .await?;
    Ok(())
}

/// One model turn. The production backends are in `supervisor::core_model` and
/// `supervisor::restricted`.
#[async_trait]
pub trait ModelTurn: Send + Sync {
    async fn complete(&self, prompt: &str) -> Result<String>;

    /// Why no turn can run now (a stop, a limit, no core yet), asked before a job's script runs.
    async fn held(&self) -> Result<Option<String>> {
        Ok(None)
    }

    /// Cron agent jobs pass the Hermes model id and `enabled_toolsets`.
    /// The default ignores both and runs [`Self::complete`].
    async fn complete_with(
        &self,
        prompt: &str,
        model: Option<&str>,
        toolsets: &[String],
    ) -> Result<String> {
        let _ = (model, toolsets);
        self.complete(prompt).await
    }

    /// Typed turn for the supervisor judge. A backend that can name its failure (the retained
    /// mhc supervisor) returns [`TurnFault::Supervisor`](crate::supervisor::fault::TurnFault) and
    /// honors `context`; the default runs [`Self::complete`] and reports a legacy error.
    ///
    /// `deadline` bounds the whole call. It is the callee's to enforce: a caller that drops the
    /// turn at its own timeout looks like a cancellation to the engine, and the failure is lost.
    async fn complete_typed(
        &self,
        prompt: &str,
        context: crate::supervisor::fault::TurnContext,
        deadline: Option<std::time::Duration>,
    ) -> std::result::Result<String, crate::supervisor::fault::TurnFault> {
        use crate::supervisor::fault::TurnFault;
        let _ = context;
        let turn = self.complete(prompt);
        match deadline {
            Some(limit) => tokio::time::timeout(limit, turn)
                .await
                .map_err(|_| TurnFault::TimedOut)?,
            None => turn.await,
        }
        .map_err(TurnFault::Other)
    }

    /// True only for the retained mhc supervisor engine. The judge then skips the
    /// typesafe-judge breaker and the omo fallback daily cap (neither is this engine's), does
    /// not count its calls toward that cap, and applies only an explicitly configured
    /// supervisor budget, reported as a typed fault.
    fn is_supervisor_engine(&self) -> bool {
        false
    }
}

/// The decision instruction; `suggested` is asked for in the owner's language.
fn kibitzer_prompt() -> String {
    format!(
        "Return only JSON with exactly wake (boolean), reason (string), suggested (string), target_lane (string or null). Decide whether the owner needs proactive action. Do not perform actions. Set wake to true only when there is something concrete the owner should act on now (from the open owner items, recent events and lanes); otherwise set wake to false. When wake is true, write suggested as a short message in {}: a short factual list of the 1-3 open items and their state, not things to do.",
        crate::locale::current().language_name()
    )
}

/// Something concrete the owner can act on now: an open owner item, a new inbox item not
/// decided yet, a blocked/not-done/failed lane of this lead, a cron problem waiting on the owner,
/// or an undelivered question/blocker event. This is the kibitzer's deterministic waking class,
/// in place of a per-wake judge call.
async fn owner_action_available(pool: &SqlitePool, lead: &str) -> Result<bool> {
    let count: i64 = sqlx::query_scalar(
        "SELECT
           (SELECT COUNT(*) FROM inbox_decisions d JOIN inbox_items i ON i.id = d.item_id
             WHERE d.class = 'owner' AND d.status = 'open')
         + (SELECT COUNT(*) FROM inbox_items i
             WHERE NOT EXISTS (SELECT 1 FROM inbox_decisions d WHERE d.item_id = i.id))
         + (SELECT COUNT(*) FROM lanes
             WHERE lead_session_key = ? AND status IN ('blocked','not_done','failed'))
         + (SELECT COUNT(*) FROM cron_problems WHERE status = 'needs_owner')
         + (SELECT COUNT(*) FROM lane_events
             WHERE lead_session_key = ? AND delivered_at IS NULL
               AND kind IN ('blocked','question','stale','not_done','cron_problem'))",
    )
    .bind(lead)
    .bind(lead)
    .fetch_one(pool)
    .await?;
    Ok(count > 0)
}

/// Consumes one armed generation. A model failure puts the generation back; a quiet class (no
/// owner action available), a hold, or a decision whose `wake` is false stays consumed.
pub async fn evaluate(pool: &SqlitePool, lead: &str, model: &dyn ModelTurn) -> Result<bool> {
    evaluate_at(pool, lead, model, Utc::now()).await
}

pub async fn evaluate_at(
    pool: &SqlitePool,
    lead: &str,
    model: &dyn ModelTurn,
    now: DateTime<Utc>,
) -> Result<bool> {
    evaluate_with(
        pool,
        lead,
        model,
        now,
        crate::owner_directives::current(pool),
    )
    .await
}

/// [`evaluate_at`] with the owner directive load given; it is awaited only when a model turn is
/// due, so a test can read the stored projection instead of the owner's memory repo.
async fn evaluate_with(
    pool: &SqlitePool,
    lead: &str,
    model: &dyn ModelTurn,
    now: DateTime<Utc>,
    directives: impl std::future::Future<Output = Result<Option<crate::owner_directives::Projection>>>,
) -> Result<bool> {
    ensure_lead(pool, lead).await?;
    let state = load_arm(pool, lead, now).await?;
    if next_due(now, &state).is_none_or(|due| due > now) {
        return Ok(false);
    }
    let admitted = now.timestamp_millis();
    let reserved = sqlx::query(
        "UPDATE kibitzer_state SET consumed = generation, admitted_ms = ? WHERE lead = ? AND generation > consumed AND (admitted_ms IS NULL OR admitted_ms <= ?)",
    )
    .bind(admitted)
    .bind(lead)
    .bind((now - SPACING).timestamp_millis())
    .execute(pool)
    .await?;
    if reserved.rows_affected() != 1 {
        return Ok(false);
    }
    // Quiet class: with nothing to act on, no model turn is worth a wake.
    match owner_action_available(pool, lead).await {
        Ok(true) => {}
        Ok(false) => return Ok(false),
        Err(error) => {
            restore_admitted(pool, lead, admitted).await?;
            return Err(error);
        }
    }
    let directives = match directives.await {
        Ok(projection) => projection.map(|projection| projection.body),
        Err(error) => {
            tracing::warn!("owner directive projection unavailable for the kibitzer: {error}");
            None
        }
    };
    let document = match state_document(pool, lead, directives.as_deref()).await {
        Ok(document) => document,
        Err(error) => {
            restore_admitted(pool, lead, admitted).await?;
            return Err(error);
        }
    };
    let prompt = format!("{}\n\n{document}", kibitzer_prompt());
    let cause = crate::usage::CallCause::new(CAUSE);
    let reply = match crate::usage::with_cause(cause, model.complete(&prompt)).await {
        Ok(reply) => reply,
        Err(_) => {
            restore_admitted(pool, lead, admitted).await?;
            return Ok(false);
        }
    };
    let decision = match parse_decision(&reply) {
        Ok(decision) => decision,
        Err(_) => {
            restore_admitted(pool, lead, admitted).await?;
            return Ok(false);
        }
    };
    if !decision.wake {
        return Ok(false);
    }
    let state = report_state(pool, lead).await?;
    // Put the state before prose: lane dispatch bounds event bodies to 600 characters.
    let body = format!(
        "[report_state={state}] {}",
        serde_json::to_string(&decision).map_err(|error| HubError::message(error.to_string()))?
    );
    let start = day_start(now);
    // The event is recorded already delivered: it counts toward the daily cap, and the lane
    // dispatcher never turns it into a lead turn (the legacy kibitzer lead wake is gone).
    let delivered = now.to_rfc3339();
    let inserted = sqlx::query(
        "INSERT INTO lane_events(lane_key, lead_session_key, kind, body, created_at, delivered_at, delivery_reason, subject_id, state_id, wake_policy)
         SELECT NULL, ?, 'kibitzer', ?, ?, ?, 'owner_notice', ?, ?, 'wake'
         WHERE (SELECT count(*) FROM lane_events WHERE kind = 'kibitzer' AND lead_session_key = ? AND julianday(created_at) >= julianday(?) AND julianday(created_at) < julianday(?)) < 6",
    )
    .bind(lead)
    .bind(body)
    .bind(now.to_rfc3339())
    .bind(&delivered)
    .bind(format!("kibitzer:{lead}"))
    .bind(&state)
    .bind(lead)
    .bind(start.to_rfc3339())
    .bind((start + TimeDelta::days(1)).to_rfc3339())
    .execute(pool)
    .await?;
    if inserted.rows_affected() != 1 {
        return Ok(false);
    }
    // The same topic and state identity as the wake event, so an unchanged reminder is not
    // repeated. It is an open-items summary, not a request: it rides the digest.
    let report = crate::report_gate::Report::new(
        uuid::Uuid::new_v4().to_string(),
        "kibitzer",
        format!("kibitzer:open-items:{lead}"),
        crate::report_gate::Salience::Fyi,
        decision.suggested,
    )
    .with_state(&state);
    crate::owner_alert::notify_report(pool, lead, &report).await?;
    Ok(true)
}

async fn load_arm(pool: &SqlitePool, lead: &str, now: DateTime<Utc>) -> Result<ArmState> {
    let row: Option<(i64, i64, Option<i64>)> = sqlx::query_as(
        "SELECT generation, consumed, admitted_ms FROM kibitzer_state WHERE lead = ?",
    )
    .bind(lead)
    .fetch_optional(pool)
    .await?;
    let (generation, consumed, admitted_ms) = row.unwrap_or((0, 0, None));
    let wakes: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM lane_events WHERE kind = 'kibitzer' AND lead_session_key = ? AND julianday(created_at) >= julianday(?) AND julianday(created_at) < julianday(?)",
    )
    .bind(lead)
    .bind(day_start(now).to_rfc3339())
    .bind((day_start(now) + TimeDelta::days(1)).to_rfc3339())
    .fetch_one(pool)
    .await?;
    Ok(ArmState {
        generation,
        consumed,
        admitted: admitted_ms.and_then(DateTime::from_timestamp_millis),
        wakes_today: wakes,
        enabled: true,
    })
}

async fn restore_admitted(pool: &SqlitePool, lead: &str, admitted: i64) -> Result<()> {
    sqlx::query(
        "UPDATE kibitzer_state SET consumed = consumed - 1 WHERE lead = ? AND admitted_ms = ? AND consumed = generation",
    )
    .bind(lead)
    .bind(admitted)
    .execute(pool)
    .await?;
    Ok(())
}

async fn report_state(pool: &SqlitePool, lead: &str) -> Result<String> {
    let items: Vec<(String, String)> = sqlx::query_as(
        "SELECT item_id, status FROM inbox_decisions WHERE class = 'owner' AND status = 'open' ORDER BY item_id",
    ).fetch_all(pool).await?;
    let lanes: Vec<(String, String)> = sqlx::query_as(
        "SELECT key, status FROM lanes WHERE lead_session_key = ? AND status IN ('blocked','not_done','failed') ORDER BY key",
    ).bind(lead).fetch_all(pool).await?;
    let problems: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT job_id, kind, signature FROM cron_problems WHERE status = 'needs_owner' ORDER BY job_id, kind, signature",
    ).fetch_all(pool).await?;
    let state = serde_json::to_string(&(items, lanes, problems))
        .map_err(|error| HubError::message(error.to_string()))?;
    Ok(crate::report_gate::state_hash(&state))
}

async fn state_document(pool: &SqlitePool, lead: &str, directives: Option<&str>) -> Result<String> {
    let lanes: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT key, status, title FROM lanes WHERE lead_session_key = ? AND status IN ('queued','working','blocked','done_claimed','not_done','verified_done') ORDER BY created_at, key",
    )
    .bind(lead)
    .fetch_all(pool)
    .await?;
    let events: Vec<(String, String)> = sqlx::query_as(
        "SELECT kind, body FROM lane_events WHERE lead_session_key = ? OR kind = 'cron_problem' ORDER BY created_at DESC, id DESC LIMIT 10",
    )
    .bind(lead)
    .fetch_all(pool)
    .await?;
    let mut messages: Vec<(String, String)> = sqlx::query_as(
        "SELECT role, content FROM messages WHERE session_key = ? ORDER BY created_at DESC, id DESC LIMIT 30",
    )
    .bind(lead)
    .fetch_all(pool)
    .await?;
    messages.reverse();
    let memories: Vec<(String,)> = sqlx::query_as(
        "SELECT text FROM supervisor_memory
          WHERE kind = 'note' AND session_key = ? ORDER BY updated_at DESC LIMIT 10",
    )
    .bind(lead)
    .fetch_all(pool)
    .await?;
    let owner_items: Vec<OwnerItemRow> = sqlx::query_as(
        "SELECT i.source, COALESCE(i.thread_ref, i.title, i.id), i.title, i.author, i.snippet, i.received_at
         FROM inbox_decisions d JOIN inbox_items i ON i.id = d.item_id
         WHERE d.class = 'owner' AND d.status = 'open'
         ORDER BY i.received_at DESC, i.id DESC",
    )
    .fetch_all(pool)
    .await?;
    let mut document = String::new();
    if let Some(directives) = directives.filter(|body| !body.is_empty()) {
        document.push_str(directives);
        document.push_str("\n\n");
    }
    document.push_str("Open lanes:\n");
    for (key, status, title) in lanes {
        document.push_str(&format!("{key} {status}: {title}\n"));
    }
    document.push_str(&owner_items_section(&owner_items));
    document.push_str("Recent events:\n");
    for (kind, body) in events.into_iter().rev() {
        document.push_str(&format!("{kind}: {body}\n"));
    }
    document.push_str("Owner preferences:\n");
    for (memory,) in memories {
        document.push_str(&memory);
        document.push('\n');
    }
    let precedents: Vec<(String, String)> =
        sqlx::query_as("SELECT signature, decision FROM action_precedents ORDER BY id LIMIT 10")
            .fetch_all(pool)
            .await?;
    let lines: Vec<String> = precedents
        .iter()
        .map(|(signature, decision)| format!("{signature} {decision}"))
        .collect();
    document.push_str(&crate::context::render_pack(
        &[("Precedents:", &lines)],
        crate::context::MAX_PACK_CHARS,
    ));
    document.push_str("Recent messages:\n");
    for (role, content) in messages {
        document.push_str(&format!("{role}: {content}\n"));
    }
    Ok(document)
}

/// (source, conversation, title, author, snippet, received_at) of one open owner item.
type OwnerItemRow = (
    String,
    String,
    Option<String>,
    Option<String>,
    String,
    String,
);

/// Open owner inbox items grouped per conversation, newest first. `rows` arrive newest first.
fn owner_items_section(rows: &[OwnerItemRow]) -> String {
    // (source, conversation) -> (newest row index, count), in newest-first order.
    let mut groups: Vec<((&str, &str), usize, usize)> = Vec::new();
    for (index, (source, conversation, ..)) in rows.iter().enumerate() {
        let key = (source.as_str(), conversation.as_str());
        match groups.iter_mut().find(|(group, _, _)| *group == key) {
            Some((_, _, count)) => *count += 1,
            None => groups.push((key, index, 1)),
        }
    }
    let mut section = format!(
        "Open owner items:\nTotal open owner items: {}\n",
        rows.len()
    );
    for ((source, _), newest, count) in groups.into_iter().take(15) {
        let (_, _, title, author, snippet, received_at) = &rows[newest];
        let name = title
            .as_deref()
            .filter(|title| !title.trim().is_empty())
            .or(author.as_deref())
            .unwrap_or("-");
        let line: String = snippet
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .chars()
            .take(120)
            .collect();
        section.push_str(&format!(
            "[{source}] {name} x{count} latest {received_at}: {line}\n"
        ));
    }
    section
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quiet_hours_and_spacing_both_hold_a_nudge() {
        let clock = NudgeClock::default();
        let quiet = DateTime::parse_from_rfc3339("2026-10-21T16:30:00Z")
            .unwrap()
            .with_timezone(&Utc);
        assert!(!clock.allows(quiet, None));
        let day = DateTime::parse_from_rfc3339("2026-10-21T02:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        assert!(clock.allows(day, None));
        let recent = day - TimeDelta::minutes(10);
        assert!(!clock.allows(day, Some(recent)));
        assert!(clock.allows(day, Some(day - TimeDelta::minutes(30))));
    }

    #[test]
    fn quiet_hours_are_owner_local_and_may_wrap_midnight() {
        let at = |rfc: &str| {
            DateTime::parse_from_rfc3339(rfc)
                .unwrap()
                .with_timezone(&Utc)
        };
        let clock = NudgeClock::default();
        // Seoul: 14:59Z is 23:59 (awake), 15:00Z is 00:00 and 22:59Z is 07:59 (quiet), 23:00Z
        // is 08:00 (awake).
        assert!(!clock.is_quiet(at("2026-10-21T14:59:00Z")));
        assert!(clock.is_quiet(at("2026-10-21T15:00:00Z")));
        assert!(clock.is_quiet(at("2026-10-21T22:59:00Z")));
        assert!(!clock.is_quiet(at("2026-10-21T23:00:00Z")));
        let wrapping = NudgeClock {
            quiet_start: 22,
            quiet_end: 6,
        };
        crate::locale::with(crate::locale::OwnerLocale::english_utc(), || {
            assert!(wrapping.is_quiet(at("2026-10-21T23:00:00Z")));
            assert!(wrapping.is_quiet(at("2026-10-21T05:59:00Z")));
            assert!(!wrapping.is_quiet(at("2026-10-21T06:00:00Z")));
            assert!(!wrapping.is_quiet(at("2026-10-21T21:59:00Z")));
            assert!(!wrapping.allows(at("2026-10-21T23:00:00Z"), None));
        });
    }

    #[test]
    fn quiet_hours_day_start_and_prompt_language_follow_the_owner_locale() {
        let clock = NudgeClock::default();
        // 16:30Z is 01:30 in Seoul (quiet) and 16:30 in UTC (awake).
        let at = DateTime::parse_from_rfc3339("2026-10-21T16:30:00Z")
            .unwrap()
            .with_timezone(&Utc);
        assert!(!clock.allows(at, None));
        assert!(kibitzer_prompt().contains("short message in Korean"));
        let armed = ArmState {
            generation: 1,
            consumed: 0,
            admitted: None,
            wakes_today: 0,
            enabled: true,
        };
        // Seoul holds an armed wake until 08:00 local (23:00Z); day starts at 15:00Z.
        assert_eq!(
            next_due(at, &armed).unwrap().to_rfc3339(),
            "2026-10-21T23:00:00+00:00"
        );
        assert_eq!(day_start(at).to_rfc3339(), "2026-10-21T15:00:00+00:00");
        crate::locale::with(crate::locale::OwnerLocale::english_utc(), || {
            assert!(clock.allows(at, None));
            assert_eq!(next_due(at, &armed), Some(at));
            assert_eq!(day_start(at).to_rfc3339(), "2026-10-21T00:00:00+00:00");
            let prompt = kibitzer_prompt();
            assert!(prompt.contains("short message in English"), "{prompt}");
            assert!(!prompt.contains("Korean"), "{prompt}");
        });
    }

    #[test]
    fn an_unarmed_generation_has_no_due_time_and_the_seventh_wake_waits() {
        let now = DateTime::parse_from_rfc3339("2026-10-21T02:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let idle = ArmState {
            generation: 1,
            consumed: 1,
            admitted: None,
            wakes_today: 0,
            enabled: true,
        };
        assert!(next_due(now, &idle).is_none());
        let armed = ArmState {
            consumed: 0,
            wakes_today: 6,
            ..idle
        };
        let due = next_due(now, &armed).unwrap();
        assert!(due > now);
        let parsed = parse_decision("```json{\"wake\":true,\"reason\":\"ask\",\"suggested\":\"ping\",\"target_lane\":null}```").unwrap();
        assert!(parsed.wake);
        assert!(parse_decision("{\"wake\":true,\"reason\":\"x\",\"suggested\":\"y\"}").is_err());
    }

    struct Scripted {
        text: String,
        fail: bool,
        expect: &'static [&'static str],
        reject: &'static [&'static str],
    }

    #[async_trait]
    impl ModelTurn for Scripted {
        async fn complete(&self, prompt: &str) -> Result<String> {
            assert!(prompt.contains("Open lanes"));
            for needle in self.expect {
                assert!(
                    prompt.contains(needle),
                    "prompt lacks {needle:?}:\n{prompt}"
                );
            }
            for needle in self.reject {
                assert!(!prompt.contains(needle), "prompt has {needle:?}:\n{prompt}");
            }
            if self.fail {
                return Err(HubError::message("model down"));
            }
            Ok(self.text.clone())
        }
    }

    #[tokio::test]
    async fn report_identity_tracks_owner_blockers_not_wording_or_timestamps() {
        let pool = crate::storage::memory().await.unwrap();
        let initial = report_state(&pool, "meta").await.unwrap();
        sqlx::query("INSERT INTO cron_problems(id,job_id,kind,signature,status,created_at) VALUES('1','collect','login','account-a','needs_owner','2026-10-30T00:00:00Z')")
            .execute(&pool).await.unwrap();
        let blocked = report_state(&pool, "meta").await.unwrap();
        assert_ne!(blocked, initial);
        sqlx::query("UPDATE cron_problems SET detail = 'same issue in different words', updated_at = '2026-10-31T00:00:00Z'")
            .execute(&pool).await.unwrap();
        assert_eq!(report_state(&pool, "meta").await.unwrap(), blocked);
        sqlx::query("UPDATE cron_problems SET status = 'resolved'")
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(report_state(&pool, "meta").await.unwrap(), initial);
        sqlx::query("INSERT INTO lanes(key,title,lead_session_key,cwd,session_key,status,done_signals,last_activity_at) VALUES('task','Task','meta','/work','worker','blocked','[]','2026-10-30T00:00:00Z')")
            .execute(&pool).await.unwrap();
        assert_ne!(report_state(&pool, "meta").await.unwrap(), initial);
        assert_eq!(report_state(&pool, "another-lead").await.unwrap(), initial);
    }

    #[tokio::test]
    async fn an_armed_generation_runs_the_model_and_a_failure_restores_it() {
        let pool = crate::storage::memory().await.unwrap();
        ensure_schema(&pool).await.unwrap();
        ensure_lead(&pool, "meta").await.unwrap();
        sqlx::query(
            "INSERT INTO inbox_items(id, source, source_ref, snippet, received_at, raw_hash, collected_at) VALUES('i1','slack','r1','ping','2026-10-21T02:00:00Z','h','2026-10-21T02:00:00Z')",
        )
        .execute(&pool)
        .await
        .unwrap();
        let now = DateTime::parse_from_rfc3339("2026-10-21T02:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let model = Scripted {
            text: r#"{"wake":true,"reason":"ask","suggested":"ping","target_lane":null}"#.into(),
            fail: false,
            expect: &[],
            reject: &[],
        };
        assert!(evaluate_at(&pool, "meta", &model, now).await.unwrap());
        let body: String = sqlx::query_scalar(
            "SELECT body FROM lane_events WHERE kind = 'kibitzer' AND lead_session_key = 'meta'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert!(body.contains("\"wake\":true"));
        let identity: (Option<String>, Option<String>, String) = sqlx::query_as(
            "SELECT subject_id, state_id, wake_policy FROM lane_events WHERE kind = 'kibitzer' AND lead_session_key = 'meta'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        let state = report_state(&pool, "meta").await.unwrap();
        assert_eq!(
            identity,
            (Some("kibitzer:meta".into()), Some(state), "wake".into())
        );
        assert!(!evaluate_at(&pool, "meta", &model, now).await.unwrap());

        sqlx::query("UPDATE kibitzer_state SET generation = generation + 1 WHERE lead = 'meta'")
            .execute(&pool)
            .await
            .unwrap();
        let failing = Scripted {
            text: String::new(),
            fail: true,
            expect: &[],
            reject: &[],
        };
        assert!(!evaluate_at(&pool, "meta", &failing, now).await.unwrap());
        let (generation, consumed): (i64, i64) =
            sqlx::query_as("SELECT generation, consumed FROM kibitzer_state WHERE lead = 'meta'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert!(generation > consumed);
    }

    /// The legacy lead turn is gone: a wake reaches the owner as a daily-digest topic, never as
    /// an outbox notice or a pending lane event, with no intake record at all.
    #[tokio::test]
    async fn a_wake_becomes_a_digest_topic_not_a_lead_turn_or_owner_notice() {
        let pool = crate::storage::memory().await.unwrap();
        ensure_schema(&pool).await.unwrap();
        let lead = crate::chat::session::SessionKey::new(
            "slack",
            None::<String>,
            "DOWNR",
            None::<String>,
            "UOWNR",
        )
        .storage_key();
        let lead = lead.as_str();
        ensure_lead(&pool, lead).await.unwrap();
        let supervisor = "00000000-0000-4000-8000-000000000001";
        sqlx::query("INSERT INTO supervisor_identity(supervisor_id, owner_principal, created_at) VALUES(?, 'slack:T1:UOWNR', '2026-10-21T00:00:00Z')")
            .bind(supervisor).execute(&pool).await.unwrap();
        sqlx::query(
            "INSERT INTO inbox_items(id, source, source_ref, snippet, received_at, raw_hash, collected_at) VALUES('i1','mail','r1','please sign today','2026-10-21T02:00:00Z','h','2026-10-21T02:00:00Z')",
        )
        .execute(&pool)
        .await
        .unwrap();
        let now = DateTime::parse_from_rfc3339("2026-10-21T02:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let model = Scripted {
            text: r#"{"wake":true,"reason":"sign","suggested":"계약서 서명: 오늘 마감, 아직 미서명","target_lane":null}"#.into(),
            fail: false,
            expect: &[],
            reject: &[],
        };
        assert!(evaluate_at(&pool, lead, &model, now).await.unwrap());
        let pending: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM lane_events WHERE kind = 'kibitzer' AND delivered_at IS NULL",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(pending, 0, "no legacy lead turn is queued");
        let outbox: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM chat_outbox")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(outbox, 0, "no Action notice reaches the owner chat");
        let digest: Vec<(String, String)> =
            sqlx::query_as("SELECT topic_key, body FROM report_digest_pending")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert_eq!(
            digest,
            vec![(
                format!("kibitzer:open-items:{lead}"),
                "계약서 서명: 오늘 마감, 아직 미서명".to_owned()
            )]
        );
        let decision: (String, String) = sqlx::query_as(
            "SELECT salience, decision FROM report_suppressions WHERE source = 'kibitzer'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(decision, ("fyi".to_owned(), "digest".to_owned()));
    }

    #[tokio::test]
    async fn the_state_document_groups_open_owner_items_and_skips_dismissed_ones() {
        let pool = crate::storage::memory().await.unwrap();
        ensure_schema(&pool).await.unwrap();
        ensure_lead(&pool, "meta").await.unwrap();
        for (id, thread, title, snippet, received, status) in [
            (
                "o1",
                "t1",
                "Contract",
                "first draft",
                "2026-10-21T01:00:00Z",
                "open",
            ),
            (
                "o2",
                "t1",
                "Contract",
                "please\nsign today",
                "2026-10-21T01:30:00Z",
                "open",
            ),
            (
                "o3",
                "t2",
                "Old invoice",
                "already handled",
                "2026-10-21T01:40:00Z",
                "dismissed",
            ),
        ] {
            sqlx::query(
                "INSERT INTO inbox_items(id, source, source_ref, thread_ref, author, title, snippet, received_at, raw_hash, collected_at) VALUES(?, 'mail', ?, ?, 'boss', ?, ?, ?, 'h', ?)",
            )
            .bind(id)
            .bind(id)
            .bind(thread)
            .bind(title)
            .bind(snippet)
            .bind(received)
            .bind(received)
            .execute(&pool)
            .await
            .unwrap();
            sqlx::query(
                "INSERT INTO inbox_decisions(item_id, class, reason, status, decided_at) VALUES(?, 'owner', 'needs you', ?, ?)",
            )
            .bind(id)
            .bind(status)
            .bind(received)
            .execute(&pool)
            .await
            .unwrap();
        }
        crate::owner_directives::store(
            &pool,
            "[Owner directives]\n```owner-directives\n- 2026-10-30 boundary: drafts may be posted\n```".into(),
            Vec::new(),
        )
        .await
        .unwrap();
        let now = DateTime::parse_from_rfc3339("2026-10-21T02:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let model = Scripted {
            text: r#"{"wake":true,"reason":"sign","suggested":"sign the contract","target_lane":null}"#.into(),
            fail: false,
            expect: &[
                "- 2026-10-30 boundary: drafts may be posted",
                "Open owner items:",
                "Total open owner items: 2",
                "[mail] Contract x2 latest 2026-10-21T01:30:00Z: please sign today",
            ],
            reject: &["Old invoice", "already handled"],
        };
        // Only the projection stored above: the owner's real memory repo never reaches the test.
        assert!(evaluate_with(
            &pool,
            "meta",
            &model,
            now,
            crate::owner_directives::latest(&pool)
        )
        .await
        .unwrap());
    }
}
