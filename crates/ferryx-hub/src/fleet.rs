use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::Poll;
use std::time::Duration;

use async_trait::async_trait;
use serde_json::Value;
use tokio::sync::Mutex;

use crate::agent_control::{AgentControl, AgentOp};
use crate::error::{HubError, Result};
use crate::storage::WriteTx;
use crate::supervisor::panel_contract::{
    attention_group, ActionEntry, ActionLog, Attention, AttentionOwnership, Escalation,
    FleetSession, HealthKind, PanelSnapshot, PendingPrompt, PromptOrigin, RuleStore,
    SecretPromptMeta, SessionRef, StandingRule, WorkItem, WorkSource,
};

/// One host in a fleet list. A failure is an entry, not an error for the whole list.
#[derive(Debug, Clone, PartialEq)]
pub struct InventoryEntry {
    pub host_id: String,
    pub sessions: Vec<Value>,
    pub error: Option<String>,
    /// True when this response is the last successful list because the host hung.
    pub stale: bool,
}

/// Multi-host inventory over paired hosts. Each host is one `AgentControl::execute`
/// of `agents.list`. A hung host returns its last cached list and is marked stale.
pub struct Fleet {
    control: Arc<dyn AgentControl>,
    cache: Mutex<HashMap<String, Vec<Value>>>,
    timeout: Duration,
}

impl Fleet {
    pub fn new(control: Arc<dyn AgentControl>, timeout: Duration) -> Self {
        Self {
            control,
            cache: Mutex::new(HashMap::new()),
            timeout,
        }
    }

    pub async fn seed_cache(&self, host_id: &str, sessions: Vec<Value>) {
        self.cache.lock().await.insert(host_id.to_owned(), sessions);
    }

    pub async fn list(&self, hosts: &[String]) -> Vec<InventoryEntry> {
        let mut cache = self.cache.lock().await;
        list_hosts(self.control.as_ref(), hosts, self.timeout, &mut cache).await
    }
}

const FLEET_CACHE_HEARTBEAT: Duration = Duration::from_secs(300);
const SQLITE_IN_CHUNK_SIZE: usize = 500;
const LIST_HOSTS_CONCURRENCY: usize = 8;

/// Compares two session payloads while ignoring volatile per-poll timestamps (`observedAt`),
/// so an unchanged host inventory does not rewrite multi-page JSON blobs on every poll.
fn session_equivalent(left: &Value, right: &Value) -> bool {
    match (left, right) {
        (Value::Object(a), Value::Object(b)) => {
            let a_len = a.keys().filter(|key| key.as_str() != "observedAt").count();
            let b_len = b.keys().filter(|key| key.as_str() != "observedAt").count();
            if a_len != b_len {
                return false;
            }
            a.iter()
                .filter(|(key, _)| key.as_str() != "observedAt")
                .all(|(key, val)| b.get(key).is_some_and(|other| val == other))
        }
        _ => left == right,
    }
}

fn sessions_equivalent(left: &[Value], right: &[Value]) -> bool {
    left.len() == right.len()
        && left
            .iter()
            .zip(right)
            .all(|(a, b)| session_equivalent(a, b))
}

/// Lists `hosts` with the last successful lists kept in `pool`, so a host that hangs is shown
/// stale with its last sessions even when the caller (a CLI or a new MCP process) is new.
///
/// Unchanged host snapshots (ignoring volatile `observedAt` timestamps) are skipped while younger
/// than [`FLEET_CACHE_HEARTBEAT`], and changed or heartbeat-due hosts commit together in a single
/// write transaction to avoid WAL churn.
pub async fn list_persisted(
    control: &(impl AgentControl + ?Sized),
    pool: &sqlx::SqlitePool,
    hosts: &[String],
    timeout: Duration,
) -> Vec<InventoryEntry> {
    if hosts.is_empty() {
        return Vec::new();
    }
    let mut cache = HashMap::new();
    let mut stored: HashMap<String, (Vec<Value>, Option<chrono::DateTime<chrono::Utc>>)> =
        HashMap::new();
    for chunk in hosts.chunks(SQLITE_IN_CHUNK_SIZE) {
        let placeholders = vec!["?"; chunk.len()].join(", ");
        let sql = format!(
            "SELECT host_id, sessions, updated_at FROM fleet_inventory_cache WHERE host_id IN ({placeholders})"
        );
        let mut query = sqlx::query_as::<_, (String, String, String)>(&sql);
        for host in chunk {
            query = query.bind(host);
        }
        let rows = query.fetch_all(pool).await.unwrap_or_default();
        for (host_id, text, updated_at) in rows {
            if let Ok(sessions) = serde_json::from_str::<Vec<Value>>(&text) {
                let ts = chrono::DateTime::parse_from_rfc3339(&updated_at)
                    .ok()
                    .map(|dt| dt.with_timezone(&chrono::Utc));
                cache.insert(host_id.clone(), sessions.clone());
                stored.insert(host_id, (sessions, ts));
            }
        }
    }
    let entries = list_hosts(control, hosts, timeout, &mut cache).await;
    let now = chrono::Utc::now();
    let changed: Vec<&InventoryEntry> = entries
        .iter()
        .filter(|entry| {
            entry.error.is_none()
                && !stored.get(&entry.host_id).is_some_and(|(prev, ts)| {
                    sessions_equivalent(prev, &entry.sessions)
                        && ts.is_some_and(|prev_ts| {
                            now.signed_duration_since(prev_ts)
                                .to_std()
                                .is_ok_and(|age| age < FLEET_CACHE_HEARTBEAT)
                        })
                })
        })
        .collect();
    if !changed.is_empty() {
        let now_str = now.to_rfc3339();
        if let Ok(mut tx) = pool.begin_write().await {
            let mut ok = true;
            for entry in changed {
                let res = sqlx::query(
                    "INSERT INTO fleet_inventory_cache (host_id, sessions, updated_at) VALUES (?, ?, ?) \
                     ON CONFLICT(host_id) DO UPDATE SET sessions = excluded.sessions, updated_at = excluded.updated_at",
                )
                .bind(&entry.host_id)
                .bind(Value::Array(entry.sessions.clone()).to_string())
                .bind(&now_str)
                .execute(&mut *tx)
                .await;
                if res.is_err() {
                    ok = false;
                    break;
                }
            }
            if ok {
                let _ = tx.commit().await;
            }
        }
    }
    entries
}

/// Polls up to `concurrency` non-`'static` futures concurrently while preserving input order.
async fn run_bounded<T, Fut>(futs: Vec<Fut>, concurrency: usize) -> Vec<T>
where
    Fut: Future<Output = T>,
{
    let total = futs.len();
    if total == 0 {
        return Vec::new();
    }
    let limit = concurrency.max(1).min(total);
    let mut pending = futs.into_iter().enumerate();
    let mut active: Vec<(usize, Pin<Box<Fut>>)> = Vec::with_capacity(limit);
    let mut results: Vec<Option<T>> = (0..total).map(|_| None).collect();

    std::future::poll_fn(move |cx| loop {
        while active.len() < limit {
            let Some((idx, fut)) = pending.next() else {
                break;
            };
            active.push((idx, Box::pin(fut)));
        }
        if active.is_empty() {
            let ordered: Vec<T> = results
                .iter_mut()
                .map(|slot| slot.take().expect("every future produced a result"))
                .collect();
            return Poll::Ready(ordered);
        }
        let mut made_progress = false;
        let mut idx = 0;
        while idx < active.len() {
            match active[idx].1.as_mut().poll(cx) {
                Poll::Ready(value) => {
                    let (slot, _) = active.swap_remove(idx);
                    results[slot] = Some(value);
                    made_progress = true;
                }
                Poll::Pending => {
                    idx += 1;
                }
            }
        }
        if !made_progress {
            return Poll::Pending;
        }
    })
    .await
}

/// Lists every host concurrently (bounded to [`LIST_HOSTS_CONCURRENCY`] in-flight calls).
/// A failure is an entry. A timeout returns `cache` for that host and marks it stale.
/// Output order always matches `hosts`.
pub async fn list_hosts(
    control: &(impl AgentControl + ?Sized),
    hosts: &[String],
    timeout: Duration,
    cache: &mut HashMap<String, Vec<Value>>,
) -> Vec<InventoryEntry> {
    if hosts.is_empty() {
        return Vec::new();
    }
    let futs: Vec<_> = hosts
        .iter()
        .map(|host| {
            let host_str = host.as_str();
            async move {
                let host_arg = (host_str != "local").then_some(host_str);
                tokio::time::timeout(timeout, control.execute(host_arg, AgentOp::List)).await
            }
        })
        .collect();
    let outcomes = run_bounded(futs, LIST_HOSTS_CONCURRENCY).await;
    let mut entries = Vec::with_capacity(hosts.len());
    for (host, outcome) in hosts.iter().zip(outcomes) {
        let entry = match outcome {
            Ok(Ok(value)) => {
                let sessions = value
                    .get("sessions")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                cache.insert(host.clone(), sessions.clone());
                InventoryEntry {
                    host_id: host.clone(),
                    sessions,
                    error: None,
                    stale: false,
                }
            }
            Ok(Err(error)) => InventoryEntry {
                host_id: host.clone(),
                sessions: Vec::new(),
                error: Some(error.to_string()),
                stale: false,
            },
            Err(_) => InventoryEntry {
                host_id: host.clone(),
                sessions: cache.get(host).cloned().unwrap_or_default(),
                error: Some(HubError::message(format!("host {host} timed out")).to_string()),
                stale: true,
            },
        };
        entries.push(entry);
    }
    entries
}

/// Merges per-machine agent-control lists into the sessions clients render.
///
/// `labels` maps a host id to its display name (the host id itself when absent). A machine that
/// did not answer (`error` set, or a hung host served from cache) yields its last known
/// sessions with `stale: true`; a machine that never answered yields none. `stateSince` and
/// `screenChangedAt` are optional on the wire (older daemons omit them) and map to `None`.
pub fn merge_sessions(
    labels: &HashMap<String, String>,
    entries: &[InventoryEntry],
    now_ms: i64,
) -> Vec<FleetSession> {
    entries
        .iter()
        .flat_map(|entry| {
            let label = labels
                .get(&entry.host_id)
                .map_or(entry.host_id.as_str(), String::as_str);
            let stale = entry.stale || entry.error.is_some();
            entry
                .sessions
                .iter()
                .filter_map(move |value| fleet_session(&entry.host_id, label, value, stale, now_ms))
        })
        .collect()
}

fn fleet_session(
    host_id: &str,
    host_label: &str,
    value: &Value,
    stale: bool,
    now_ms: i64,
) -> Option<FleetSession> {
    let text = |key: &str| {
        value
            .get(key)
            .and_then(Value::as_str)
            .filter(|text| !text.is_empty())
    };
    let millis = |key: &str| value.get(key).and_then(Value::as_i64);
    let backend_id = text("sessionId")?;
    let cwd = text("cwd").unwrap_or_default();
    let title = text("title")
        .map(str::to_owned)
        .or_else(|| {
            cwd.rsplit(['/', '\\'])
                .find(|part| !part.is_empty())
                .map(str::to_owned)
        })
        .unwrap_or_else(|| backend_id.to_owned());
    let state = text("state")
        .filter(|state| matches!(*state, "working" | "blocked" | "idle"))
        .unwrap_or("unknown");
    Some(FleetSession {
        session_ref: SessionRef::new(host_id, backend_id),
        host_id: host_id.to_owned(),
        host_label: host_label.to_owned(),
        title,
        cwd: cwd.to_owned(),
        agent: text("agent").unwrap_or_default().to_owned(),
        state: state.to_owned(),
        state_source: text("stateSource").unwrap_or("none").to_owned(),
        // Wire compat only: screen text is never a supervisor decision input. An older peer
        // that omits it reads as unreadable here, and no prompt of it is answered.
        screen_readable: value
            .get("screenReadable")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        // Typed agent-event provenance. Absent from older peers: no supervisor decision may
        // treat such a session as typed.
        event_sequence: value.get("eventSequence").and_then(Value::as_u64),
        state_since_ms: millis("stateSince"),
        screen_changed_at_ms: millis("screenChangedAt"),
        pending_prompt: value
            .get("pending")
            .and_then(|pending| pending_prompt(pending, text("screenRevision"))),
        last_assistant_line: text("lastAssistantLine").map(str::to_owned),
        // The daemon's own read time, so a cached (stale) entry keeps its real age; an older
        // daemon that omits it falls back to the merge time.
        updated_at_ms: millis("observedAt").unwrap_or(now_ms),
        stale,
        health: value
            .get("health")
            .and_then(|health| serde_json::from_value::<HealthKind>(health.clone()).ok()),
        attention: value
            .get("attention")
            .and_then(|attention| serde_json::from_value::<Attention>(attention.clone()).ok()),
        reason: text("reason").map(str::to_owned),
        branch: text("branch").map(str::to_owned),
        episode_id: text("episodeId").map(str::to_owned),
        completed_at_ms: millis("completedAtMs"),
        last_seen_at_ms: millis("lastSeenAtMs"),
        lease_expires_at_ms: millis("leaseExpiresAtMs"),
        outcome: text("outcome").map(str::to_owned),
        workspace_id: text("workspaceId").map(str::to_owned),
        settled_at_ms: value.get("settledAtMs").and_then(Value::as_u64),
        snooze_until_ms: value.get("snoozeUntilMs").and_then(Value::as_u64),
        triage_revision: value.get("triageRevision").and_then(Value::as_u64),
        last_action: None,
        summary_text: None,
        summary_updated_at_ms: None,
        summary_stale: None,
        account_id: None,
        account_label: None,
        host_resource_ref: None,
        delivery_state: None,
        draft_held: None,
        unsupervised: None,
    })
}

/// Sets who handles `session` from the hub's own state and judges its group again. A live
/// handling entry for the session with no pending decision for it makes the supervisor the
/// owner of the next step; a pending decision hands it back to the owner. A session with no
/// attention (an older peer) is left as it is.
pub fn overlay_attention(
    session: &mut FleetSession,
    handling: &[ActionEntry],
    decisions: &[Escalation],
) {
    session.unsupervised = crate::supervisor::health::unsupervised(session);
    let Some(attention) = session.attention.as_mut() else {
        return;
    };
    let ours = |session_ref: &SessionRef| session_ref.as_str() == session.session_ref.as_str();
    let decided = decisions.iter().any(|decision| ours(&decision.session_ref));
    let handled = handling
        .iter()
        .filter(|entry| entry.live)
        .any(|entry| entry.session_ref.as_ref().is_some_and(ours));
    if handled && !decided {
        attention.axes.ownership = AttentionOwnership::Supervisor;
    } else if attention.axes.ownership == AttentionOwnership::Supervisor {
        attention.axes.ownership = AttentionOwnership::Owner;
    }
    attention.group = attention_group(&attention.axes);
}

async fn load_attention_sources(
    sources: &PanelSources,
    since_ms: i64,
) -> (Vec<ActionEntry>, Vec<Escalation>) {
    tokio::join!(
        async {
            match &sources.log {
                Some(store) => store.list_today(since_ms).await.unwrap_or_default(),
                None => Vec::new(),
            }
        },
        async {
            match &sources.escalations {
                Some(source) => source.pending().await.unwrap_or_default(),
                None => Vec::new(),
            }
        },
    )
}

/// [`overlay_attention`] for one live session frame, over the stores in `sources`: the action
/// log since `since_ms` and the pending decisions. A store that fails counts as empty.
pub async fn overlay_attention_from_sources(
    mut session: FleetSession,
    sources: &PanelSources,
    since_ms: i64,
) -> FleetSession {
    let (log, decisions) = load_attention_sources(sources, since_ms).await;
    overlay_attention(&mut session, &log, &decisions);
    session
}

/// [`overlay_attention`] for a batch of session frames, reading the action log since `since_ms`
/// and the pending decisions once in parallel instead of once per session. A store that fails
/// counts as empty.
pub async fn overlay_attention_all(
    mut sessions: Vec<FleetSession>,
    sources: &PanelSources,
    since_ms: i64,
) -> Vec<FleetSession> {
    if sessions.is_empty() {
        return sessions;
    }
    let (log, decisions) = load_attention_sources(sources, since_ms).await;
    for session in &mut sessions {
        overlay_attention(session, &log, &decisions);
    }
    sessions
}

/// The daemon's `pending` card (a reference prompt or open inbox ask) as the panel's prompt.
pub fn pending_prompt(pending: &Value, screen_revision: Option<&str>) -> Option<PendingPrompt> {
    let text = |key: &str| {
        pending
            .get(key)
            .and_then(Value::as_str)
            .filter(|text| !text.is_empty())
    };
    let prompt_id = text("id").or_else(|| text("promptId"))?.to_owned();
    let kind = match text("kind") {
        Some("approval" | "plan") => "approval",
        Some("permission") => "permission",
        _ => "question",
    };
    let origin = pending
        .get("origin")
        .and_then(|value| serde_json::from_value::<PromptOrigin>(value.clone()).ok())
        .unwrap_or(PromptOrigin::Screen);
    let replace_key = text("replaceKey").map(str::to_owned);
    let blocking = pending
        .get("blocking")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let secret_meta = pending
        .get("secretMeta")
        .and_then(|value| serde_json::from_value::<SecretPromptMeta>(value.clone()).ok());
    Some(PendingPrompt {
        origin,
        replace_key,
        blocking,
        secret_meta,
        prompt_id,
        kind: kind.to_owned(),
        question: text("question")
            .or(text("title"))
            .unwrap_or_default()
            .to_owned(),
        command: (kind == "approval")
            .then(|| text("body").or_else(|| text("command")).map(str::to_owned))
            .flatten(),
        options: pending
            .get("options")
            .and_then(Value::as_array)
            .map(|options| {
                options
                    .iter()
                    .filter_map(|option| {
                        option
                            .as_str()
                            .or_else(|| option.get("label").and_then(Value::as_str))
                    })
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default(),
        screen_revision: screen_revision
            .or_else(|| text("screenRevision"))
            .map(str::to_owned),
    })
}

/// Decisions the supervisor escalated to the owner and that are still open. The concrete store
/// comes with the answer-on-behalf work; the panel only reads it.
#[async_trait]
pub trait EscalationSource: Send + Sync {
    async fn pending(&self) -> Result<Vec<Escalation>>;
}

/// The stores behind the panel. Every one is optional: an unconfigured store is an empty section.
#[derive(Clone, Default)]
pub struct PanelSources {
    pub log: Option<Arc<dyn ActionLog>>,
    pub rules: Option<Arc<dyn RuleStore>>,
    pub escalations: Option<Arc<dyn EscalationSource>>,
    pub work: Option<Arc<dyn WorkSource>>,
}

/// A legacy refusal row that records no action: an unknown-agent incident whose session moved
/// on by itself, written before refusals waited a confirmation window. Hidden from the panel,
/// never deleted. Every such row names its session as evidence, so evidence is not the test.
pub fn is_refusal_noise(entry: &ActionEntry) -> bool {
    entry.kind == crate::supervisor::panel_contract::ActionKind::Finished
        && entry.incident_key.starts_with("recovery:refused:")
        && entry.summary.ends_with("no longer needs recovery")
}

/// Assembles the panel snapshot. `log` is every action entry updated since `since_ms` (minus
/// [`is_refusal_noise`] rows) and
/// `handling` its live subset; `work` is every open supervisor goal plus the ones completed or
/// cancelled since `since_ms`. A store that fails is logged and shown empty, never an error for
/// the whole panel. With no hub running (`hub_running == false`) the panel asks for setup.
pub async fn assemble_panel(
    sources: &PanelSources,
    sessions: Vec<FleetSession>,
    paused: bool,
    hub_running: bool,
    since_ms: i64,
) -> PanelSnapshot {
    let log: Vec<ActionEntry> = match &sources.log {
        Some(store) => store.list_today(since_ms).await.unwrap_or_else(|error| {
            tracing::warn!(%error, "panel: action log unavailable");
            Vec::new()
        }),
        None => Vec::new(),
    };
    let log: Vec<ActionEntry> = log.into_iter().filter(|e| !is_refusal_noise(e)).collect();
    let rules: Vec<StandingRule> = match &sources.rules {
        Some(store) => store.list().await.unwrap_or_else(|error| {
            tracing::warn!(%error, "panel: rule store unavailable");
            Vec::new()
        }),
        None => Vec::new(),
    };
    let decisions: Vec<Escalation> = match &sources.escalations {
        Some(source) => source.pending().await.unwrap_or_else(|error| {
            tracing::warn!(%error, "panel: escalation source unavailable");
            Vec::new()
        }),
        None => Vec::new(),
    };
    let work: Vec<WorkItem> = match &sources.work {
        Some(source) => source.list(since_ms).await.unwrap_or_else(|error| {
            tracing::warn!(%error, "panel: work list unavailable");
            Vec::new()
        }),
        None => Vec::new(),
    };
    let mut sessions = sessions;
    for session in &mut sessions {
        overlay_attention(session, &log, &decisions);
    }
    PanelSnapshot {
        unsupervised_hosts: Vec::new(),
        decisions,
        handling: log.iter().filter(|entry| entry.live).cloned().collect(),
        sessions,
        log,
        rules,
        paused,
        setup_required: !hub_running,
        work,
        pr_lane: None,
    }
}

/// Copies each session's stored rolling summary (T24) onto it with
/// [`crate::sessions::summary::apply_view`]. Opt-in: with summaries off (`enabled == false`, the
/// default) nothing is read and every session keeps `summary_text: None`. Only a written
/// summary row is shown; a dry-run-only row or no row leaves the session as it is. Rows are keyed
/// by the daemon session id the summary pass ran for. A read failure is logged and leaves that
/// session without a summary. Never calls a model.
pub async fn apply_summaries(
    pool: &sqlx::SqlitePool,
    sessions: &mut [FleetSession],
    enabled: bool,
) {
    if !enabled {
        return;
    }
    for session in sessions.iter_mut() {
        let backend_id = session.session_ref.backend_session_id().to_owned();
        match crate::sessions::summary::summary_view(pool, &backend_id, None).await {
            Ok(Some(view)) => crate::sessions::summary::apply_view(session, &view),
            Ok(None) => {}
            Err(error) => {
                tracing::warn!(%error, session = %session.session_ref, "panel: session summary unavailable");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent_control::RecordingControl;
    use serde_json::json;
    use std::sync::atomic::Ordering;

    #[tokio::test]
    async fn list_keeps_a_failed_host_as_an_entry_and_a_hung_host_as_stale_cache() {
        let control = Arc::new(RecordingControl::default());
        *control.result.lock().unwrap() = json!({"sessions": [{"sessionId": "live"}]});
        control.fail_hosts.lock().unwrap().insert("down".into());
        let fleet = Fleet::new(control.clone(), Duration::from_millis(30));
        fleet
            .seed_cache("hung", vec![json!({"sessionId": "cached"})])
            .await;

        let first = fleet.list(&["local".into(), "down".into()]).await;
        assert_eq!(first[0].sessions[0]["sessionId"], "live");
        assert!(first[0].error.is_none());
        assert!(!first[0].stale);
        assert!(first[1].error.as_ref().unwrap().contains("down"));
        assert!(first[1].sessions.is_empty());
        assert!(!first[1].stale);

        control.hang.store(true, Ordering::SeqCst);
        let hung = fleet.list(&["hung".into()]).await;
        assert!(hung[0].stale);
        assert_eq!(hung[0].sessions[0]["sessionId"], "cached");
        assert!(hung[0].error.as_ref().unwrap().contains("timed out"));
    }

    #[tokio::test]
    async fn persisted_list_shows_a_hung_host_with_its_last_sessions_across_callers() {
        let pool = crate::storage::memory().await.unwrap();
        let control = Arc::new(RecordingControl::default());
        *control.result.lock().unwrap() = json!({"sessions": [{"sessionId": "remote-pane"}]});
        let hosts = vec!["h1".to_string()];
        let first =
            list_persisted(control.as_ref(), &pool, &hosts, Duration::from_millis(30)).await;
        assert!(!first[0].stale);

        // A new caller with no in-memory state, and the host now hangs.
        control.hang.store(true, Ordering::SeqCst);
        let hung = list_persisted(control.as_ref(), &pool, &hosts, Duration::from_millis(30)).await;
        assert!(hung[0].stale);
        assert_eq!(hung[0].sessions[0]["sessionId"], "remote-pane");
    }

    #[tokio::test]
    async fn persisted_list_skips_sqlite_write_when_only_observed_at_changes() {
        let pool = crate::storage::memory().await.unwrap();
        let control = Arc::new(RecordingControl::default());
        let hosts = vec!["h1".to_string()];

        *control.result.lock().unwrap() =
            json!({"sessions": [{"sessionId": "p1", "state": "idle", "observedAt": 1000}]});
        let _ = list_persisted(control.as_ref(), &pool, &hosts, Duration::from_millis(30)).await;
        let first_ts: String =
            sqlx::query_scalar("SELECT updated_at FROM fleet_inventory_cache WHERE host_id = 'h1'")
                .fetch_one(&pool)
                .await
                .unwrap();

        *control.result.lock().unwrap() =
            json!({"sessions": [{"sessionId": "p1", "state": "idle", "observedAt": 2000}]});
        let second =
            list_persisted(control.as_ref(), &pool, &hosts, Duration::from_millis(30)).await;
        assert_eq!(second[0].sessions[0]["observedAt"], 2000);
        let second_ts: String =
            sqlx::query_scalar("SELECT updated_at FROM fleet_inventory_cache WHERE host_id = 'h1'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(
            first_ts, second_ts,
            "only observedAt changed so SQLite row must not be rewritten"
        );

        *control.result.lock().unwrap() =
            json!({"sessions": [{"sessionId": "p1", "state": "blocked", "observedAt": 3000}]});
        let _ = list_persisted(control.as_ref(), &pool, &hosts, Duration::from_millis(30)).await;
        let third_sessions: String =
            sqlx::query_scalar("SELECT sessions FROM fleet_inventory_cache WHERE host_id = 'h1'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert!(
            third_sessions.contains("blocked"),
            "semantic change must persist immediately"
        );
    }

    fn host_entry(
        host: &str,
        sessions: Vec<Value>,
        error: Option<&str>,
        stale: bool,
    ) -> InventoryEntry {
        InventoryEntry {
            host_id: host.into(),
            sessions,
            error: error.map(str::to_owned),
            stale,
        }
    }

    #[test]
    fn merge_builds_refs_and_marks_machines_that_did_not_answer_stale() {
        let labels = HashMap::from([("mac".to_string(), "This Mac".to_string())]);
        let entries = vec![
            host_entry(
                "mac",
                vec![json!({
                    "sessionId": "s1", "cwd": "/work/ferryx", "agent": "claude",
                    "state": "blocked", "stateSource": "provider",
                    "stateSince": 1000, "screenChangedAt": 2000,
                    "screenRevision": "r7", "lastAssistantLine": "Done with the migration",
                    "pending": {"id": "p1", "kind": "approval", "question": "Run it?",
                        "body": "sqlx migrate run", "options": [{"label": "Allow"}, {"label": "Deny"}]},
                })],
                None,
                false,
            ),
            host_entry(
                "win",
                vec![json!({"sessionId": "w1", "state": "working", "stateSource": "screen"})],
                None,
                false,
            ),
            host_entry(
                "linux",
                vec![json!({"sessionId": "l1", "state": "idle"})],
                Some("host linux timed out"),
                true,
            ),
            host_entry("down", Vec::new(), Some("down unreachable"), false),
        ];
        let merged = merge_sessions(&labels, &entries, 42);
        assert_eq!(
            merged.len(),
            3,
            "an offline machine with no cache has no sessions"
        );

        let mac = &merged[0];
        assert_eq!(mac.session_ref, SessionRef::new("mac", "s1"));
        assert_eq!(mac.host_label, "This Mac");
        assert_eq!(mac.title, "ferryx");
        assert_eq!(mac.state, "blocked");
        assert_eq!(mac.state_since_ms, Some(1000));
        assert_eq!(mac.screen_changed_at_ms, Some(2000));
        assert_eq!(
            mac.last_assistant_line.as_deref(),
            Some("Done with the migration")
        );
        assert_eq!(mac.updated_at_ms, 42);
        assert!(!mac.stale);
        let prompt = mac.pending_prompt.as_ref().expect("pending prompt");
        assert_eq!(prompt.prompt_id, "p1");
        assert_eq!(prompt.kind, "approval");
        assert_eq!(prompt.command.as_deref(), Some("sqlx migrate run"));
        assert_eq!(prompt.options, vec!["Allow", "Deny"]);
        assert_eq!(prompt.screen_revision.as_deref(), Some("r7"));

        let win = &merged[1];
        assert_eq!(win.session_ref, SessionRef::new("win", "w1"));
        assert_eq!(win.host_label, "win", "an unlabeled host shows its id");
        assert_eq!(
            win.state_since_ms, None,
            "an older daemon omits the timestamps"
        );
        assert_eq!(win.screen_changed_at_ms, None);
        assert_eq!(win.last_assistant_line, None);
        assert!(!win.stale);

        let linux = &merged[2];
        assert_eq!(linux.session_ref, SessionRef::new("linux", "l1"));
        assert!(
            linux.stale,
            "a host that timed out is served from cache, stale"
        );
    }

    #[test]
    fn a_session_keeps_the_time_its_daemon_read_it_not_the_merge_time() {
        let entries = vec![host_entry(
            "mac",
            vec![
                json!({"sessionId": "fresh", "observedAt": 5000, "stateSince": 1000}),
                json!({"sessionId": "old-daemon"}),
            ],
            Some("host mac timed out"),
            true,
        )];
        let merged = merge_sessions(&HashMap::new(), &entries, 99_000);
        assert_eq!(
            merged[0].updated_at_ms, 5000,
            "a cached entry keeps its real age"
        );
        assert_eq!(merged[0].state_since_ms, Some(1000));
        assert!(merged[0].stale);
        assert_eq!(
            merged[1].updated_at_ms, 99_000,
            "no observedAt falls back to the merge time"
        );
    }

    struct FakeLog(Vec<ActionEntry>);

    #[async_trait]
    impl ActionLog for FakeLog {
        async fn upsert_incident(&self, entry: ActionEntry) -> Result<ActionEntry> {
            Ok(entry)
        }
        async fn list_today(&self, _since_ms: i64) -> Result<Vec<ActionEntry>> {
            Ok(self.0.clone())
        }
        async fn mark_undone(&self, _id: i64, _now_ms: i64) -> Result<()> {
            Ok(())
        }
    }

    struct FakeRules;

    #[async_trait]
    impl RuleStore for FakeRules {
        async fn list(&self) -> Result<Vec<StandingRule>> {
            Ok(crate::supervisor::panel_contract::default_rules())
        }
        async fn upsert(&self, rule: StandingRule) -> Result<StandingRule> {
            Ok(rule)
        }
    }

    struct FakeEscalations(Vec<Escalation>);

    #[async_trait]
    impl EscalationSource for FakeEscalations {
        async fn pending(&self) -> Result<Vec<Escalation>> {
            Ok(self.0.clone())
        }
    }

    fn action(id: i64, live: bool) -> ActionEntry {
        use crate::supervisor::panel_contract::ActionKind;
        ActionEntry {
            id,
            incident_key: format!("incident-{id}"),
            session_ref: None,
            kind: ActionKind::Retried,
            summary: "Retried".into(),
            basis: "default rule".into(),
            evidence: Vec::new(),
            undo: None,
            live,
            created_at_ms: 1,
            updated_at_ms: 2,
        }
    }

    fn one_session() -> Vec<FleetSession> {
        merge_sessions(
            &HashMap::new(),
            &[host_entry(
                "mac",
                vec![json!({"sessionId": "s1"})],
                None,
                false,
            )],
            1,
        )
    }

    async fn store_summary(
        pool: &sqlx::SqlitePool,
        session_id: &str,
        text: &str,
        dry_run_at: Option<i64>,
    ) {
        sqlx::query(
            "INSERT INTO session_summaries(session_id, summary_text, source_message_count,
                source_content_hash, model_id, input_tokens, output_tokens, estimated_cost_microusd,
                updated_at_ms, dry_run_completed_at_ms)
             VALUES (?, ?, 4, 'hash', 'openai/gpt-4o-mini', 10, 10, 5, 42, ?)",
        )
        .bind(session_id)
        .bind(text)
        .bind(dry_run_at)
        .execute(pool)
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn stored_summaries_reach_fleet_sessions_only_when_enabled() {
        let pool = crate::storage::memory().await.unwrap();
        let mut sessions = merge_sessions(
            &HashMap::new(),
            &[host_entry(
                "mac",
                vec![json!({"sessionId": "s1"}), json!({"sessionId": "s2"})],
                None,
                false,
            )],
            1,
        );
        store_summary(&pool, "s1", "Fixing the release build", None).await;

        apply_summaries(&pool, &mut sessions, false).await;
        assert!(
            sessions
                .iter()
                .all(|session| session.summary_text.is_none()),
            "off by default"
        );
        assert!(sessions
            .iter()
            .all(|session| session.summary_updated_at_ms.is_none()));

        apply_summaries(&pool, &mut sessions, true).await;
        assert_eq!(
            sessions[0].summary_text.as_deref(),
            Some("Fixing the release build")
        );
        assert_eq!(sessions[0].summary_updated_at_ms, Some(42));
        assert_eq!(sessions[0].summary_stale, Some(false));
        assert_eq!(
            sessions[1].summary_text, None,
            "a session without a row has no summary"
        );

        let wire = serde_json::to_value(&sessions[0]).unwrap();
        assert_eq!(wire["summaryText"], "Fixing the release build");
    }

    #[tokio::test]
    async fn a_dry_run_only_row_shows_no_summary() {
        let pool = crate::storage::memory().await.unwrap();
        let mut sessions = one_session();
        store_summary(&pool, "s1", "", Some(7)).await;
        apply_summaries(&pool, &mut sessions, true).await;
        assert_eq!(sessions[0].summary_text, None);
        assert_eq!(sessions[0].summary_stale, None);
    }

    #[tokio::test]
    async fn panel_assembles_every_section_and_asks_for_setup_only_without_a_hub() {
        let escalation = Escalation {
            session_ref: SessionRef::new("mac", "s1"),
            prompt: PendingPrompt {
                origin: crate::supervisor::panel_contract::PromptOrigin::Screen,
                replace_key: None,
                blocking: false,
                secret_meta: None,
                prompt_id: "p1".into(),
                kind: "approval".into(),
                question: "Run the migration?".into(),
                command: None,
                options: vec!["Allow".into(), "Deny".into()],
                screen_revision: None,
            },
            recommended_index: 1,
            reason: "non-local database".into(),
            created_at_ms: 3,
        };
        let sources = PanelSources {
            log: Some(Arc::new(FakeLog(vec![action(1, true), action(2, false)]))),
            rules: Some(Arc::new(FakeRules)),
            escalations: Some(Arc::new(FakeEscalations(vec![escalation.clone()]))),
            work: None,
        };
        let panel = assemble_panel(&sources, one_session(), true, true, 0).await;
        assert_eq!(panel.decisions, vec![escalation]);
        assert_eq!(panel.sessions.len(), 1);
        assert_eq!(panel.log.len(), 2);
        assert_eq!(
            panel
                .handling
                .iter()
                .map(|entry| entry.id)
                .collect::<Vec<_>>(),
            vec![1]
        );
        assert_eq!(panel.rules.len(), 4);
        assert!(panel.paused);
        assert!(!panel.setup_required);

        let no_hub = assemble_panel(&sources, Vec::new(), false, false, 0).await;
        assert!(no_hub.setup_required, "no hub running asks for setup");
        assert!(!no_hub.paused);

        let unconfigured =
            assemble_panel(&PanelSources::default(), one_session(), false, true, 0).await;
        assert!(unconfigured.decisions.is_empty());
        assert!(unconfigured.handling.is_empty());
        assert!(unconfigured.log.is_empty());
        assert!(unconfigured.rules.is_empty());
        assert_eq!(unconfigured.sessions.len(), 1);
    }

    #[tokio::test]
    async fn the_panel_hides_legacy_refusal_noise_without_deleting_it() {
        use crate::supervisor::panel_contract::{ActionKind, EvidenceRef};
        let evidence = vec![EvidenceRef {
            kind: "session".into(),
            id: "mac:s1".into(),
        }];
        let mut noise = action(1, false);
        noise.kind = ActionKind::Finished;
        noise.incident_key = "recovery:refused:mac:s1:g0".into();
        noise.summary = "work s1 no longer needs recovery".into();
        noise.evidence = evidence.clone();
        // Same incident shape, but the supervisor escalated it: kept.
        let mut asked = noise.clone();
        asked.id = 2;
        asked.incident_key = "recovery:refused:mac:s1:g1".into();
        asked.kind = ActionKind::Escalated;
        asked.summary = "Left work s1 alone: no known resume text for agent omo".into();
        // A real retry that finished: kept.
        let mut retried = noise.clone();
        retried.id = 3;
        retried.incident_key = "recovery:upstream:mac:g0".into();
        retried.summary = "work s1 no longer needs recovery".into();
        let rows = vec![noise.clone(), asked, retried];
        let sources = PanelSources {
            log: Some(Arc::new(FakeLog(rows.clone()))),
            ..PanelSources::default()
        };
        let panel = assemble_panel(&sources, Vec::new(), false, true, 0).await;
        assert_eq!(
            panel.log.iter().map(|e| e.id).collect::<Vec<_>>(),
            vec![2, 3]
        );
        assert!(is_refusal_noise(&noise));
        // The store itself still returns every row.
        assert_eq!(sources.log.unwrap().list_today(0).await.unwrap(), rows);
    }

    fn attended(session_id: &str, demand: &str) -> Value {
        json!({
            "sessionId": session_id, "state": "blocked",
            "attention": {
                "axes": {"demand": demand, "activity": "stopped", "completion": "none",
                    "read": "unread", "ownership": "owner"},
                "group": "needsYou"
            }
        })
    }

    #[test]
    fn an_old_peer_without_attention_still_parses_and_a_new_one_carries_it() {
        use crate::supervisor::panel_contract::{AttentionDemand, AttentionGroup};
        let entries = vec![host_entry(
            "mac",
            vec![
                json!({"sessionId": "old", "state": "idle"}),
                attended("new", "question"),
            ],
            None,
            false,
        )];
        let merged = merge_sessions(&HashMap::new(), &entries, 1);
        assert_eq!(merged.len(), 2);
        assert_eq!(merged[0].attention, None, "an old peer has no attention");
        assert_eq!(merged[0].state, "idle");
        let attention = merged[1].attention.expect("a new peer's attention");
        assert_eq!(attention.axes.demand, AttentionDemand::Question);
        assert_eq!(attention.group, AttentionGroup::NeedsYou);
    }

    #[test]
    fn an_old_peer_without_branch_still_parses_and_a_new_one_carries_it() {
        let entries = vec![host_entry(
            "mac",
            vec![
                json!({"sessionId": "old", "state": "working"}),
                json!({"sessionId": "new", "state": "working", "branch": "ferryx/ws1/refactor"}),
                json!({"sessionId": "blank", "state": "working", "branch": ""}),
            ],
            None,
            false,
        )];
        let merged = merge_sessions(&HashMap::new(), &entries, 1);
        assert_eq!(merged.len(), 3);
        assert_eq!(merged[0].branch, None, "an old peer has no branch");
        assert_eq!(merged[0].state, "working");
        assert_eq!(merged[1].branch.as_deref(), Some("ferryx/ws1/refactor"));
        assert_eq!(merged[2].branch, None, "an empty branch is no branch");
        let wire = serde_json::to_value(&merged[0]).unwrap();
        assert!(
            wire.get("branch").is_none(),
            "an absent branch stays off the wire: {wire}"
        );
    }

    #[test]
    fn episode_metadata_is_optional_for_legacy_peers_and_preserved_for_new_peers() {
        let entries = vec![host_entry(
            "mac",
            vec![
                json!({"sessionId": "old"}),
                json!({"sessionId": "new", "episodeId": "ep-1", "completedAtMs": 1000,
                    "lastSeenAtMs": 2000, "leaseExpiresAtMs": 3000,
                    "outcome": "error", "workspaceId": "ws-1"}),
            ],
            None,
            false,
        )];
        let merged = merge_sessions(&HashMap::new(), &entries, 1);
        let old = &merged[0];
        assert_eq!(old.episode_id, None);
        assert_eq!(old.completed_at_ms, None);
        assert_eq!(old.last_seen_at_ms, None);
        assert_eq!(old.lease_expires_at_ms, None);
        assert_eq!(old.outcome, None);
        assert_eq!(old.workspace_id, None);
        let new = &merged[1];
        assert_eq!(new.episode_id.as_deref(), Some("ep-1"));
        assert_eq!(new.completed_at_ms, Some(1000));
        assert_eq!(new.last_seen_at_ms, Some(2000));
        assert_eq!(new.lease_expires_at_ms, Some(3000));
        assert_eq!(new.outcome.as_deref(), Some("error"));
        assert_eq!(new.workspace_id.as_deref(), Some("ws-1"));
    }

    #[test]
    fn overlay_attention_keeps_supervisor_work_visible_but_suppresses_stopped_demands() {
        use crate::supervisor::panel_contract::{AttentionActivity, AttentionGroup};
        let mut session = merge_sessions(
            &HashMap::new(),
            &[host_entry(
                "mac",
                vec![attended("s1", "error")],
                None,
                false,
            )],
            1,
        )
        .remove(0);
        session.attention.as_mut().unwrap().axes.activity = AttentionActivity::Working;
        let handling = [handled("s1", true)];
        overlay_attention(&mut session, &handling, &[]);
        let attention = session.attention.unwrap();
        assert_eq!(attention.axes.ownership, AttentionOwnership::Supervisor);
        assert_eq!(attention.group, AttentionGroup::Working);

        session.attention.as_mut().unwrap().axes.activity = AttentionActivity::Stopped;
        overlay_attention(&mut session, &handling, &[]);
        let attention = session.attention.unwrap();
        assert_eq!(attention.axes.ownership, AttentionOwnership::Supervisor);
        assert_eq!(attention.group, AttentionGroup::Seen);
    }

    fn handled(session: &str, live: bool) -> ActionEntry {
        ActionEntry {
            session_ref: Some(SessionRef::new("mac", session)),
            ..action(9, live)
        }
    }

    #[tokio::test]
    async fn a_handled_session_is_seen_until_it_is_escalated_back_to_the_owner() {
        use crate::supervisor::panel_contract::{AttentionGroup, AttentionOwnership};
        let sessions = || {
            merge_sessions(
                &HashMap::new(),
                &[host_entry(
                    "mac",
                    vec![attended("s1", "error"), attended("s2", "error")],
                    None,
                    false,
                )],
                1,
            )
        };
        let handling = vec![handled("s1", true), handled("s2", false)];
        let sources = PanelSources {
            log: Some(Arc::new(FakeLog(handling.clone()))),
            ..PanelSources::default()
        };
        let panel = assemble_panel(&sources, sessions(), false, true, 0).await;
        let s1 = panel.sessions[0].attention.unwrap();
        assert_eq!(
            panel.sessions[0].updated_at_ms,
            sessions()[0].updated_at_ms,
            "a hand-over keeps the read's stamp, so the owner row read with it replaces it again"
        );
        assert_eq!(s1.axes.ownership, AttentionOwnership::Supervisor);
        assert_eq!(s1.group, AttentionGroup::Seen);
        let s2 = panel.sessions[1].attention.unwrap();
        assert_eq!(
            s2.group,
            AttentionGroup::NeedsYou,
            "a finished handling entry hands nothing over"
        );

        let escalation = Escalation {
            session_ref: SessionRef::new("mac", "s1"),
            prompt: PendingPrompt {
                origin: crate::supervisor::panel_contract::PromptOrigin::Screen,
                replace_key: None,
                blocking: false,
                secret_meta: None,
                prompt_id: "p".into(),
                kind: "question".into(),
                question: "?".into(),
                command: None,
                options: Vec::new(),
                screen_revision: None,
            },
            recommended_index: 0,
            reason: "r".into(),
            created_at_ms: 1,
        };
        let escalated = PanelSources {
            escalations: Some(Arc::new(FakeEscalations(vec![escalation]))),
            ..sources.clone()
        };
        let frame = overlay_attention_from_sources(sessions().remove(0), &escalated, 0).await;
        let s1 = frame.attention.unwrap();
        assert_eq!(
            s1.axes.ownership,
            AttentionOwnership::Owner,
            "an escalation returns it to the owner"
        );
        assert_eq!(s1.group, AttentionGroup::NeedsYou);
        let frame = overlay_attention_from_sources(sessions().remove(0), &sources, 0).await;
        assert_eq!(
            frame.attention.unwrap().group,
            AttentionGroup::Seen,
            "a live frame uses the same rule"
        );
    }

    #[tokio::test]
    async fn persisted_list_skips_wal_writes_when_only_observed_at_changes() {
        let dir = std::env::temp_dir().join(format!(
            "ferryx-fleet-wal-unchanged-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("hub.sqlite");
        let wal = dir.join("hub.sqlite-wal");
        let pool = crate::storage::connect(&db).await.unwrap();
        let control = Arc::new(RecordingControl::default());
        let hosts = vec!["h1".to_string(), "h2".to_string()];

        *control.result.lock().unwrap() = json!({
            "sessions": [{
                "sessionId": "s1",
                "state": "idle",
                "screenRevision": "v1-abc",
                "observedAt": 1000,
                "lastAssistantLine": "x".repeat(8192),
            }]
        });
        list_persisted(control.as_ref(), &pool, &hosts, Duration::from_millis(30)).await;
        let initial_updated: String =
            sqlx::query_scalar("SELECT updated_at FROM fleet_inventory_cache WHERE host_id = 'h1'")
                .fetch_one(&pool)
                .await
                .unwrap();
        let wal_after_first = std::fs::metadata(&wal).map(|m| m.len()).unwrap_or(0);

        for tick in 1..=100 {
            *control.result.lock().unwrap() = json!({
                "sessions": [{
                    "sessionId": "s1",
                    "state": "idle",
                    "screenRevision": "v1-abc",
                    "observedAt": 1000 + tick,
                    "lastAssistantLine": "x".repeat(8192),
                }]
            });
            list_persisted(control.as_ref(), &pool, &hosts, Duration::from_millis(30)).await;
        }
        let updated_after_idle: String =
            sqlx::query_scalar("SELECT updated_at FROM fleet_inventory_cache WHERE host_id = 'h1'")
                .fetch_one(&pool)
                .await
                .unwrap();
        let wal_after_idle = std::fs::metadata(&wal).map(|m| m.len()).unwrap_or(0);
        assert_eq!(updated_after_idle, initial_updated);
        assert_eq!(
            wal_after_idle, wal_after_first,
            "100 unchanged polls with volatile observedAt must write zero WAL bytes"
        );

        // Once the cached timestamp ages past FLEET_CACHE_HEARTBEAT, updated_at refreshes.
        let expired_ts = (chrono::Utc::now() - chrono::Duration::seconds(301)).to_rfc3339();
        sqlx::query("UPDATE fleet_inventory_cache SET updated_at = ? WHERE host_id = 'h1'")
            .bind(&expired_ts)
            .execute(&pool)
            .await
            .unwrap();
        list_persisted(control.as_ref(), &pool, &hosts, Duration::from_millis(30)).await;
        let refreshed_updated: String =
            sqlx::query_scalar("SELECT updated_at FROM fleet_inventory_cache WHERE host_id = 'h1'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_ne!(
            refreshed_updated, expired_ts,
            "stale cache entry past FLEET_CACHE_HEARTBEAT must refresh updated_at"
        );

        // A real state transition must persist immediately.
        *control.result.lock().unwrap() = json!({
            "sessions": [{
                "sessionId": "s1",
                "state": "working",
                "screenRevision": "v1-def",
                "observedAt": 9999,
                "lastAssistantLine": "x".repeat(8192),
            }]
        });
        list_persisted(control.as_ref(), &pool, &hosts, Duration::from_millis(30)).await;
        let stored: String =
            sqlx::query_scalar("SELECT sessions FROM fleet_inventory_cache WHERE host_id = 'h1'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert!(
            stored.contains("\"working\""),
            "real state change must persist: {stored}"
        );

        crate::storage::close_fully(&pool).await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn overlay_attention_all_matches_per_session_and_queries_sources_once() {
        use std::sync::atomic::AtomicUsize;

        struct CountingLog {
            entries: Vec<ActionEntry>,
            calls: Arc<AtomicUsize>,
        }

        #[async_trait]
        impl ActionLog for CountingLog {
            async fn upsert_incident(&self, entry: ActionEntry) -> Result<ActionEntry> {
                Ok(entry)
            }
            async fn list_today(&self, _since_ms: i64) -> Result<Vec<ActionEntry>> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                Ok(self.entries.clone())
            }
            async fn mark_undone(&self, _id: i64, _now_ms: i64) -> Result<()> {
                Ok(())
            }
        }

        struct CountingEscalations {
            items: Vec<Escalation>,
            calls: Arc<AtomicUsize>,
        }

        #[async_trait]
        impl EscalationSource for CountingEscalations {
            async fn pending(&self) -> Result<Vec<Escalation>> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                Ok(self.items.clone())
            }
        }

        let input = merge_sessions(
            &HashMap::new(),
            &[host_entry(
                "mac",
                vec![
                    attended("s1", "error"),
                    attended("s2", "error"),
                    attended("s3", "error"),
                    json!({"sessionId": "s4"}),
                ],
                None,
                false,
            )],
            1,
        );
        let handling = vec![
            handled("s1", true),
            handled("s2", true),
            handled("s3", false),
        ];
        let escalations = vec![Escalation {
            session_ref: SessionRef::new("mac", "s2"),
            prompt: PendingPrompt {
                prompt_id: "p2".into(),
                kind: "question".into(),
                question: "Continue?".into(),
                command: None,
                options: Vec::new(),
                screen_revision: None,
                origin: crate::supervisor::panel_contract::PromptOrigin::Screen,
                replace_key: None,
                blocking: false,
                secret_meta: None,
            },
            recommended_index: 0,
            reason: "needs owner".into(),
            created_at_ms: 1,
        }];

        let log_calls = Arc::new(AtomicUsize::new(0));
        let esc_calls = Arc::new(AtomicUsize::new(0));
        let sources = PanelSources {
            log: Some(Arc::new(CountingLog {
                entries: handling.clone(),
                calls: Arc::clone(&log_calls),
            })),
            escalations: Some(Arc::new(CountingEscalations {
                items: escalations.clone(),
                calls: Arc::clone(&esc_calls),
            })),
            ..PanelSources::default()
        };

        let empty = overlay_attention_all(Vec::new(), &sources, 0).await;
        assert!(empty.is_empty());
        assert_eq!(log_calls.load(Ordering::SeqCst), 0);
        assert_eq!(esc_calls.load(Ordering::SeqCst), 0);

        let batched = overlay_attention_all(input.clone(), &sources, 0).await;
        assert_eq!(log_calls.load(Ordering::SeqCst), 1);
        assert_eq!(esc_calls.load(Ordering::SeqCst), 1);

        let ref_sources = PanelSources {
            log: Some(Arc::new(FakeLog(handling))),
            escalations: Some(Arc::new(FakeEscalations(escalations))),
            ..PanelSources::default()
        };
        let mut expected = Vec::with_capacity(input.len());
        for session in input {
            expected.push(overlay_attention_from_sources(session, &ref_sources, 0).await);
        }
        assert_eq!(batched, expected);
    }

    #[tokio::test]
    async fn list_hosts_queries_hosts_concurrently_and_preserves_input_order() {
        struct BarrierControl {
            barrier: Arc<tokio::sync::Barrier>,
            alpha_done: Arc<tokio::sync::Notify>,
        }

        #[async_trait]
        impl AgentControl for BarrierControl {
            async fn execute(&self, host_id: Option<&str>, _op: AgentOp) -> Result<Value> {
                let host = host_id.unwrap_or("local");
                // Both hosts must enter execute() concurrently to pass the barrier;
                // serial execution deadlocks here until the per-host timeout fires.
                self.barrier.wait().await;
                if host == "zeta" {
                    // Force "alpha" to finish before "zeta" to prove order preservation.
                    self.alpha_done.notified().await;
                } else if host == "alpha" {
                    self.alpha_done.notify_one();
                }
                Ok(json!({ "sessions": [{ "sessionId": format!("sess-{host}") }] }))
            }
        }

        let control = BarrierControl {
            barrier: Arc::new(tokio::sync::Barrier::new(2)),
            alpha_done: Arc::new(tokio::sync::Notify::new()),
        };
        let hosts = vec!["zeta".to_string(), "alpha".to_string()];
        let mut cache = HashMap::new();
        let entries = list_hosts(&control, &hosts, Duration::from_secs(2), &mut cache).await;

        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].host_id, "zeta");
        assert!(entries[0].error.is_none());
        assert!(!entries[0].stale);
        assert_eq!(entries[0].sessions[0]["sessionId"], "sess-zeta");

        assert_eq!(entries[1].host_id, "alpha");
        assert!(entries[1].error.is_none());
        assert!(!entries[1].stale);
        assert_eq!(entries[1].sessions[0]["sessionId"], "sess-alpha");

        assert_eq!(cache["zeta"][0]["sessionId"], "sess-zeta");
        assert_eq!(cache["alpha"][0]["sessionId"], "sess-alpha");
    }

    #[tokio::test]
    async fn list_persisted_batches_cache_lookup_and_preserves_host_order() {
        use std::sync::atomic::AtomicBool;

        struct PerHostControl {
            hang: AtomicBool,
        }

        #[async_trait]
        impl AgentControl for PerHostControl {
            async fn execute(&self, host_id: Option<&str>, _op: AgentOp) -> Result<Value> {
                if self.hang.load(Ordering::SeqCst) {
                    std::future::pending::<()>().await;
                }
                let host = host_id.unwrap_or("local");
                Ok(json!({ "sessions": [{ "sessionId": format!("sess-{host}") }] }))
            }
        }

        let pool = crate::storage::memory().await.unwrap();
        let control = PerHostControl {
            hang: AtomicBool::new(false),
        };
        assert!(
            list_persisted(&control, &pool, &[], Duration::from_millis(30))
                .await
                .is_empty()
        );

        let hosts = vec!["h3".to_string(), "h1".to_string(), "h2".to_string()];
        let live = list_persisted(&control, &pool, &hosts, Duration::from_secs(2)).await;
        assert_eq!(
            live.iter().map(|e| e.host_id.as_str()).collect::<Vec<_>>(),
            vec!["h3", "h1", "h2"]
        );
        assert_eq!(
            live.iter()
                .map(|e| e.sessions[0]["sessionId"].as_str().unwrap())
                .collect::<Vec<_>>(),
            vec!["sess-h3", "sess-h1", "sess-h2"]
        );

        // New caller with hanging hosts must hydrate every host from the batched SQLite query
        // and preserve the exact requested host order.
        control.hang.store(true, Ordering::SeqCst);
        let stale = list_persisted(&control, &pool, &hosts, Duration::from_millis(30)).await;
        assert_eq!(
            stale.iter().map(|e| e.host_id.as_str()).collect::<Vec<_>>(),
            vec!["h3", "h1", "h2"]
        );
        assert!(stale.iter().all(|e| e.stale && e.error.is_some()));
        assert_eq!(
            stale
                .iter()
                .map(|e| e.sessions[0]["sessionId"].as_str().unwrap())
                .collect::<Vec<_>>(),
            vec!["sess-h3", "sess-h1", "sess-h2"]
        );
    }

    #[test]
    fn merge_sessions_propagates_triage_and_inbox_prompt_origins() {
        let labels = HashMap::from([("local".to_string(), "This Mac".to_string())]);
        let entries = vec![host_entry(
            "local",
            vec![
                json!({
                    "sessionId": "s-ask",
                    "state": "blocked",
                    "settledAtMs": 1234,
                    "snoozeUntilMs": 5678,
                    "triageRevision": 3,
                    "pending": {
                        "id": "inbox-v1:1",
                        "kind": "question",
                        "question": "Deploy now?",
                        "options": [{ "label": "yes" }, { "label": "no" }],
                        "origin": "inboxAsk",
                        "replaceKey": "deploy",
                        "blocking": true,
                    }
                }),
                json!({
                    "sessionId": "s-secret",
                    "state": "blocked",
                    "triageRevision": 1,
                    "pending": {
                        "id": "inbox-v1:2",
                        "kind": "question",
                        "question": "Provide GITHUB_TOKEN",
                        "options": [],
                        "origin": "inboxSecret",
                        "blocking": true,
                        "secretMeta": {
                            "name": "GITHUB_TOKEN",
                            "ephemeralPubkeyB64": "pub-a",
                            "machineAttachPubkeyB64": "pub-b",
                        }
                    }
                }),
            ],
            None,
            false,
        )];

        let merged = merge_sessions(&labels, &entries, 99);
        assert_eq!(merged.len(), 2);

        let ask = &merged[0];
        assert_eq!(ask.settled_at_ms, Some(1234));
        assert_eq!(ask.snooze_until_ms, Some(5678));
        assert_eq!(ask.triage_revision, Some(3));
        let p_ask = ask.pending_prompt.as_ref().expect("ask prompt");
        assert_eq!(p_ask.origin, PromptOrigin::InboxAsk);
        assert_eq!(p_ask.replace_key.as_deref(), Some("deploy"));
        assert!(p_ask.blocking);
        assert_eq!(p_ask.options, vec!["yes", "no"]);

        let secret = &merged[1];
        assert_eq!(secret.triage_revision, Some(1));
        let p_secret = secret.pending_prompt.as_ref().expect("secret prompt");
        assert_eq!(p_secret.origin, PromptOrigin::InboxSecret);
        assert!(p_secret.blocking);
        assert_eq!(
            p_secret.secret_meta.as_ref().map(|m| m.name.as_str()),
            Some("GITHUB_TOKEN")
        );
    }
}
