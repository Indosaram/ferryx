//! A Discord voice utterance continues the text channel's pane.
//!
//! omo binds the voice channel to the text [`SessionKey`] and routes the transcript
//! through that session (`MultiplexerVoiceModel`). The spoken text is the assistant
//! rows that turn stored, not a second model call. Here the text session is the pane
//! `route_inbound` would send a typed message to. The reply is that pane's new
//! assistant lines, or the new screen suffix once the pane is idle.

use crate::storage::WriteTx;
use std::collections::HashMap;
use std::sync::{Arc, Mutex as StdMutex, OnceLock};

use serde_json::Value;
use sqlx::SqlitePool;
use uuid::Uuid;

use crate::agent_control::{AgentControl, AgentOp};
use crate::chat::router::{inbound_pane, route_inbound, Inbound, ProfileRouter};
use crate::chat::session::SessionKey;
use crate::error::{HubError, Result};
use crate::sessions::external::{screen_diff, snapshot_from_read, PaneSnapshot};
use crate::storage::now_rfc3339;

const VOICE_TURN_TIMEOUT_MS: u64 = 120_000;

pub struct VoiceTurnContext {
    pub pool: SqlitePool,
    pub profiles: ProfileRouter,
    pub meta_session_id: String,
    pub control: Arc<dyn AgentControl>,
}

struct Installed {
    context: StdMutex<Option<Arc<VoiceTurnContext>>>,
}

fn installed() -> &'static Installed {
    static SLOT: OnceLock<Installed> = OnceLock::new();
    SLOT.get_or_init(|| Installed {
        context: StdMutex::new(None),
    })
}

fn bindings() -> &'static StdMutex<HashMap<u64, SessionKey>> {
    static BOUND: OnceLock<StdMutex<HashMap<u64, SessionKey>>> = OnceLock::new();
    BOUND.get_or_init(|| StdMutex::new(HashMap::new()))
}

pub fn install(context: Arc<VoiceTurnContext>) {
    if let Ok(mut slot) = installed().context.lock() {
        *slot = Some(context);
    }
}

fn context() -> Option<Arc<VoiceTurnContext>> {
    installed()
        .context
        .lock()
        .ok()
        .and_then(|slot| slot.clone())
}

/// Guild text channel a typed Discord message uses. The sender is not part of the key.
pub fn discord_text_session(guild_id: u64, channel_id: &str) -> SessionKey {
    SessionKey::new(
        "discord",
        Some(guild_id.to_string()),
        channel_id,
        None::<String>,
        "",
    )
}

const MAX_VOICE_BINDINGS: usize = 256;

pub fn bind(voice_channel: u64, session: SessionKey) {
    if let Ok(mut map) = bindings().lock() {
        if map.len() >= MAX_VOICE_BINDINGS && !map.contains_key(&voice_channel) {
            if let Some(evict) = map.keys().next().copied() {
                map.remove(&evict);
            }
        }
        map.insert(voice_channel, session);
    }
}

pub fn bound(voice_channel: u64) -> Option<SessionKey> {
    bindings()
        .lock()
        .ok()
        .and_then(|map| map.get(&voice_channel).cloned())
}

/// Routes one transcript and returns the assistant text that turn produced.
pub async fn respond_bound(
    voice_channel: u64,
    speaker: Option<u64>,
    transcript: &str,
) -> Result<String> {
    let ctx =
        context().ok_or_else(|| HubError::message("voice turns have no session multiplexer"))?;
    respond_with_speaker(&ctx, voice_channel, speaker, transcript).await
}

pub async fn respond_with_speaker(
    ctx: &VoiceTurnContext,
    voice_channel: u64,
    speaker: Option<u64>,
    transcript: &str,
) -> Result<String> {
    let session = bound(voice_channel).ok_or_else(|| {
        HubError::message(format!(
            "no text session is bound to voice channel {voice_channel}"
        ))
    })?;
    let message_id = Uuid::new_v4();
    let inbound = voice_inbound(&session, speaker, transcript, message_id);
    let session_id = inbound_pane(&inbound, &ctx.profiles, &ctx.meta_session_id);
    let before = read_pane(ctx.control.as_ref(), &session_id).await;
    let cursor = event_cursor(ctx.control.as_ref(), &session_id).await?;
    ensure_session(&ctx.pool, &session).await?;
    insert_message(
        &ctx.pool,
        &session,
        &message_id.to_string(),
        "user",
        transcript,
    )
    .await?;
    route_inbound(
        &inbound,
        &ctx.profiles,
        &ctx.meta_session_id,
        ctx.control.as_ref(),
    )
    .await?;
    if let Err(error) = crate::chat::router::remember_inbound_origin(
        &ctx.pool,
        &inbound,
        &ctx.profiles,
        &ctx.meta_session_id,
    )
    .await
    {
        tracing::warn!(%error, "voice chat origin was not stored");
    }
    let before = before?;
    let revision = (!before.revision.is_empty())
        .then(|| before.revision.clone())
        .or(cursor.pane_revision);
    let wait = AgentOp::Wait {
        session_id: session_id.clone(),
        until: "idle".into(),
        instance: Some(cursor.instance),
        after_revision: revision,
        after: cursor.after,
        timeout_ms: VOICE_TURN_TIMEOUT_MS,
    };
    let waited = ctx.control.execute(None, wait).await?;
    // A gap here is not the idle reading this turn waited for: the log lost the cursor or the
    // daemon restarted after the send. The transcript is already out, so the turn fails instead
    // of sending it again.
    if waited.get("gap").and_then(Value::as_bool) == Some(true) {
        return Err(HubError::message(format!(
            "pane {session_id} answered the voice turn's wait with a gap, so its idle reading \
             cannot be ordered after the transcript already sent"
        )));
    }
    let after = read_pane(ctx.control.as_ref(), &session_id).await?;
    let parts = assistant_parts(&before, &after);
    if parts.is_empty() {
        return Err(HubError::message("voice turn produced no assistant reply"));
    }
    for part in &parts {
        insert_message(
            &ctx.pool,
            &session,
            &Uuid::new_v4().to_string(),
            "assistant",
            part,
        )
        .await?;
    }
    assistant_reply_after(&ctx.pool, &session, message_id).await
}

pub fn voice_inbound(
    session: &SessionKey,
    speaker: Option<u64>,
    transcript: &str,
    message_id: Uuid,
) -> Inbound {
    Inbound {
        platform: session.platform.clone(),
        guild_id: session.guild_id.clone(),
        channel_id: session.channel_id.clone(),
        thread_id: session.thread_id.clone(),
        user_id: speaker.map(|id| id.to_string()).unwrap_or_default(),
        text: transcript.to_owned(),
        parent_chat_id: None,
        reply_to_message_id: None,
        event_id: Some(format!("voice:{message_id}")),
    }
}

/// Assistant rows written after this utterance, oldest first.
pub async fn assistant_reply_after(
    pool: &SqlitePool,
    session: &SessionKey,
    inbound_id: Uuid,
) -> Result<String> {
    let rows: Vec<(String,)> = sqlx::query_as(
        "SELECT content FROM messages
         WHERE session_key = ? AND role = 'assistant'
           AND sequence > COALESCE((SELECT sequence FROM messages WHERE id = ?), 0)
         ORDER BY sequence ASC",
    )
    .bind(session.storage_key())
    .bind(inbound_id.to_string())
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|row| row.0)
        .filter(|text| !text.trim().is_empty())
        .collect::<Vec<_>>()
        .join("\n\n"))
}

/// New assistant lines when the pane published history. Otherwise the screen suffix.
pub fn assistant_parts(before: &PaneSnapshot, after: &PaneSnapshot) -> Vec<String> {
    if !before.history.is_empty()
        && after.history.len() > before.history.len()
        && after.history.starts_with(&before.history[..])
    {
        return nonempty(&after.history[before.history.len()..]);
    }
    if before.revision == after.revision && before.screen == after.screen {
        return Vec::new();
    }
    let text = if before.screen.is_empty() {
        after.screen.trim().to_owned()
    } else {
        screen_diff(&before.screen, &after.screen).trim().to_owned()
    };
    if text.is_empty() {
        Vec::new()
    } else {
        vec![text]
    }
}

fn nonempty(lines: &[String]) -> Vec<String> {
    lines
        .iter()
        .map(|line| line.trim().to_owned())
        .filter(|line| !line.is_empty())
        .collect()
}

async fn read_pane(control: &dyn AgentControl, session_id: &str) -> Result<PaneSnapshot> {
    let value = control
        .execute(
            None,
            AgentOp::Read {
                session_id: session_id.to_owned(),
            },
        )
        .await?;
    Ok(snapshot_of(&value))
}

fn snapshot_of(value: &Value) -> PaneSnapshot {
    let mut snapshot = snapshot_from_read(value);
    if snapshot.revision.is_empty() {
        if let Some(revision) = value
            .pointer("/session/screenRevision")
            .and_then(Value::as_str)
        {
            snapshot.revision = revision.to_owned();
        }
    }
    snapshot
}

struct EventCursor {
    instance: String,
    after: u64,
    pane_revision: Option<String>,
}

async fn event_cursor(control: &dyn AgentControl, session_id: &str) -> Result<EventCursor> {
    let value = control
        .execute(None, AgentOp::Events { instance: None, after: 0 })
        .await
        .map_err(|error| {
            HubError::message(format!("could not establish agent event cursor: {error}"))
        })?;
    // A question about no epoch is always a gap, even on a log with no readings: the reply is the
    // admission record, and its snapshot is the baseline the turn waits from.
    let gap = value.get("gap").and_then(Value::as_bool) == Some(true);
    let snapshot = value.get("snapshot").and_then(Value::as_array);
    if gap && snapshot.is_none() {
        return Err(HubError::message("an agent event cursor gap has no snapshot to resume from"));
    }
    let instance = value
        .get("instance")
        .and_then(Value::as_str)
        .filter(|instance| !instance.is_empty())
        .ok_or_else(|| HubError::message("agent event cursor has no epoch"))?
        .to_owned();
    let after = value
        .get("afterSequence")
        .and_then(Value::as_u64)
        .ok_or_else(|| HubError::message("agent event cursor has no sequence"))?;
    let pane_revision = snapshot
        .into_iter()
        .flatten()
        .find(|reading| reading.get("sessionId").and_then(Value::as_str) == Some(session_id))
        .and_then(|reading| reading.get("screenRevision"))
        .and_then(Value::as_str)
        .filter(|revision| !revision.is_empty())
        .map(str::to_owned);
    Ok(EventCursor {
        instance,
        after,
        pane_revision,
    })
}

async fn ensure_session(pool: &SqlitePool, key: &SessionKey) -> Result<()> {
    sqlx::query(
        "INSERT INTO sessions (session_key, platform, guild_id, channel_id, thread_id, user_id, state_json)
         VALUES (?, ?, ?, ?, ?, ?, '{}') ON CONFLICT(session_key) DO NOTHING",
    )
    .bind(key.storage_key())
    .bind(&key.platform)
    .bind(&key.guild_id)
    .bind(&key.channel_id)
    .bind(&key.thread_id)
    .bind(&key.user_id)
    .execute(pool)
    .await?;
    Ok(())
}

async fn insert_message(
    pool: &SqlitePool,
    session: &SessionKey,
    id: &str,
    role: &str,
    content: &str,
) -> Result<()> {
    let mut tx = pool.begin_write().await?;
    let sequence: i64 = sqlx::query_scalar("SELECT COALESCE(MAX(sequence), 0) + 1 FROM messages")
        .fetch_one(&mut *tx)
        .await?;
    sqlx::query(
        "INSERT INTO messages (id, session_key, role, content, sequence, created_at) VALUES (?, ?, ?, ?, ?, ?)",
    )
    .bind(id)
    .bind(session.storage_key())
    .bind(role)
    .bind(content)
    .bind(sequence)
    .bind(now_rfc3339())
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use async_trait::async_trait;
    use serde_json::json;

    use super::*;
    use crate::agent_control::AgentOp;

    #[test]
    fn a_changed_screen_suffix_is_the_assistant_reply() {
        let before = PaneSnapshot {
            revision: "r1".into(),
            screen: "hello".into(),
            history: vec![],
        };
        let after = PaneSnapshot {
            revision: "r2".into(),
            screen: "hello\nSpoken reply".into(),
            history: vec![],
        };
        assert_eq!(
            assistant_parts(&before, &after),
            vec!["Spoken reply".to_owned()]
        );
        let same = PaneSnapshot {
            revision: "r1".into(),
            screen: "hello".into(),
            history: vec![],
        };
        assert!(assistant_parts(&before, &same).is_empty());
    }

    #[tokio::test]
    async fn assistant_rows_after_the_voice_turn_are_joined_in_order() {
        let pool = crate::storage::memory().await.unwrap();
        let session = discord_text_session(7, "42");
        ensure_session(&pool, &session).await.unwrap();
        let prior = Uuid::new_v4();
        let user = Uuid::new_v4();
        for (id, role, content) in [(prior, "assistant", "before"), (user, "user", "heard")] {
            insert_message(&pool, &session, &id.to_string(), role, content)
                .await
                .unwrap();
        }
        for content in ["first", "second"] {
            insert_message(
                &pool,
                &session,
                &Uuid::new_v4().to_string(),
                "assistant",
                content,
            )
            .await
            .unwrap();
        }
        let reply = assistant_reply_after(&pool, &session, user).await.unwrap();
        assert_eq!(reply, "first\n\nsecond");
    }

    #[tokio::test]
    async fn an_unbound_voice_channel_is_refused() {
        let pool = crate::storage::memory().await.unwrap();
        let ctx = VoiceTurnContext {
            pool,
            profiles: ProfileRouter::new(vec![]),
            meta_session_id: "meta".into(),
            control: Arc::new(ScriptedControl::default()),
        };
        let error = respond_with_speaker(&ctx, u64::MAX, None, "[voice] hi")
            .await
            .unwrap_err()
            .to_string();
        assert_eq!(
            error,
            format!("no text session is bound to voice channel {}", u64::MAX)
        );
    }

    #[tokio::test]
    async fn a_voice_turn_is_sent_to_the_text_pane_and_speaks_its_reply() {
        let pool = crate::storage::memory().await.unwrap();
        let control = Arc::new(ScriptedControl::default());
        let profiles =
            ProfileRouter::from_json(r#"[{"channel":42,"pane_session_id":"lane-pane"}]"#);
        let ctx = VoiceTurnContext {
            pool: pool.clone(),
            profiles,
            meta_session_id: "meta".into(),
            control: control.clone(),
        };
        let voice_channel = 900_000_000 + u64::from(std::process::id());
        let session = discord_text_session(7, "42");
        insert_message(
            &pool,
            &session,
            &Uuid::new_v4().to_string(),
            "assistant",
            "before",
        )
        .await
        .unwrap();
        bind(voice_channel, session);
        let reply = respond_with_speaker(&ctx, voice_channel, Some(99), "[voice] hi")
            .await
            .unwrap();
        assert_eq!(reply, "first\n\nsecond");
        assert!(!reply.contains("before"));
        let ops = control.ops.lock().expect("ops").clone();
        let sends: Vec<(String, String, String)> = ops
            .iter()
            .filter_map(|op| match op {
                AgentOp::Send {
                    session_id,
                    text,
                    request_id,
                } => Some((session_id.clone(), text.clone(), request_id.clone())),
                _ => None,
            })
            .collect();
        assert_eq!(sends.len(), 1, "the transcript is sent exactly once");
        let (session_id, text, request_id) = &sends[0];
        assert_eq!(session_id, "lane-pane");
        assert!(text.contains("[voice] hi"));
        assert!(text.contains("user=99"));
        assert!(request_id.contains("voice:"));
        let admission = ops.iter().find_map(|op| match op {
            AgentOp::Events { instance, after } => Some((instance.clone(), *after)),
            _ => None,
        });
        assert_eq!(admission, Some((None, 0)), "the turn asks for an epoch");
        let wait = ops.iter().find_map(|op| match op {
            AgentOp::Wait {
                until,
                after,
                instance,
                after_revision,
                ..
            } => Some((
                until.as_str(),
                *after,
                instance.as_deref(),
                after_revision.as_deref(),
            )),
            _ => None,
        });
        assert_eq!(wait, Some(("idle", 5, Some("voice-run-1"), Some("rev-1"))));
        assert!(ops.iter().all(|op| !matches!(
            op,
            AgentOp::Send { session_id, .. } if session_id == "meta"
        )));
    }

    #[tokio::test]
    async fn a_voice_turn_admits_an_epoch_that_has_no_readings_yet() {
        let pool = crate::storage::memory().await.unwrap();
        let control = Arc::new(ScriptedControl {
            events: json!({
                "gap": true,
                "snapshot": [],
                "afterSequence": 0,
                "instance": "voice-run-1"
            }),
            ..Default::default()
        });
        let profiles =
            ProfileRouter::from_json(r#"[{"channel":42,"pane_session_id":"lane-pane"}]"#);
        let ctx = VoiceTurnContext {
            pool,
            profiles,
            meta_session_id: "meta".into(),
            control: control.clone(),
        };
        let voice_channel = 905_000_000 + u64::from(std::process::id());
        bind(voice_channel, discord_text_session(7, "42"));
        let reply = respond_with_speaker(&ctx, voice_channel, Some(99), "[voice] hi")
            .await
            .expect("an empty snapshot is still an admission");
        assert_eq!(reply, "first\n\nsecond");
        let ops = control.ops.lock().expect("ops").clone();
        assert_eq!(
            ops.iter()
                .filter(|op| matches!(op, AgentOp::Send { .. }))
                .count(),
            1,
            "the transcript is sent exactly once"
        );
        let wait = ops.iter().find_map(|op| match op {
            AgentOp::Wait {
                instance, after, ..
            } => Some((instance.clone(), *after)),
            _ => None,
        });
        assert_eq!(wait, Some((Some("voice-run-1".to_owned()), 0)));
    }

    #[tokio::test]
    async fn a_voice_turn_fails_closed_without_an_event_epoch() {
        let pool = crate::storage::memory().await.unwrap();
        let control = Arc::new(ScriptedControl {
            events: json!({ "ok": true, "afterSequence": 5 }),
            ..Default::default()
        });
        let profiles =
            ProfileRouter::from_json(r#"[{"channel":42,"pane_session_id":"lane-pane"}]"#);
        let ctx = VoiceTurnContext {
            pool,
            profiles,
            meta_session_id: "meta".into(),
            control: control.clone(),
        };
        let voice_channel = 910_000_000 + u64::from(std::process::id());
        bind(voice_channel, discord_text_session(7, "42"));
        let error = respond_with_speaker(&ctx, voice_channel, Some(99), "[voice] hi")
            .await
            .expect_err("a sequence without its epoch is not a safe cursor");
        assert!(error.to_string().contains("no epoch"), "{error}");
        let ops = control.ops.lock().expect("ops");
        assert!(ops.iter().any(|op| matches!(op, AgentOp::Events { .. })));
        assert!(!ops.iter().any(|op| matches!(op, AgentOp::Send { .. })), "do not send after cursor admission fails");
    }

    #[tokio::test]
    async fn a_voice_turn_fails_closed_without_an_event_sequence() {
        let pool = crate::storage::memory().await.unwrap();
        let control = Arc::new(ScriptedControl {
            events: json!({ "gap": false, "events": [], "instance": "voice-run-1" }),
            ..Default::default()
        });
        let profiles =
            ProfileRouter::from_json(r#"[{"channel":42,"pane_session_id":"lane-pane"}]"#);
        let ctx = VoiceTurnContext {
            pool,
            profiles,
            meta_session_id: "meta".into(),
            control: control.clone(),
        };
        let voice_channel = 915_000_000 + u64::from(std::process::id());
        bind(voice_channel, discord_text_session(7, "42"));
        respond_with_speaker(&ctx, voice_channel, Some(99), "[voice] hi")
            .await
            .expect_err("an epoch without a sequence is not a safe cursor");
        let ops = control.ops.lock().expect("ops");
        assert!(!ops.iter().any(|op| matches!(op, AgentOp::Send { .. })), "do not send");
        assert!(!ops.iter().any(|op| matches!(op, AgentOp::Wait { .. })));
    }

    #[tokio::test]
    async fn a_voice_turn_fails_closed_on_a_gap_without_a_snapshot() {
        let pool = crate::storage::memory().await.unwrap();
        let control = Arc::new(ScriptedControl {
            events: json!({ "gap": true, "afterSequence": 5, "instance": "voice-run-1" }),
            ..Default::default()
        });
        let profiles =
            ProfileRouter::from_json(r#"[{"channel":42,"pane_session_id":"lane-pane"}]"#);
        let ctx = VoiceTurnContext {
            pool,
            profiles,
            meta_session_id: "meta".into(),
            control: control.clone(),
        };
        let voice_channel = 920_000_000 + u64::from(std::process::id());
        bind(voice_channel, discord_text_session(7, "42"));
        respond_with_speaker(&ctx, voice_channel, Some(99), "[voice] hi")
            .await
            .expect_err("a gap with nothing to resume from is not an admission");
        let ops = control.ops.lock().expect("ops");
        assert!(!ops.iter().any(|op| matches!(op, AgentOp::Send { .. })), "do not send");
        assert!(!ops.iter().any(|op| matches!(op, AgentOp::Wait { .. })));
    }

    #[tokio::test]
    async fn a_wait_gap_after_the_send_fails_the_turn_without_resending() {
        let pool = crate::storage::memory().await.unwrap();
        let control = Arc::new(ScriptedControl {
            wait: json!({
                "gap": true,
                "snapshot": [reading("lane-pane", "idle", "rev-2", 1)],
                "afterSequence": 1,
                "instance": "voice-run-2"
            }),
            ..Default::default()
        });
        let profiles =
            ProfileRouter::from_json(r#"[{"channel":42,"pane_session_id":"lane-pane"}]"#);
        let session = discord_text_session(7, "42");
        let ctx = VoiceTurnContext {
            pool: pool.clone(),
            profiles,
            meta_session_id: "meta".into(),
            control: control.clone(),
        };
        let voice_channel = 925_000_000 + u64::from(std::process::id());
        bind(voice_channel, session.clone());
        respond_with_speaker(&ctx, voice_channel, Some(99), "[voice] hi")
            .await
            .expect_err("an idle reading of another epoch is not this turn's reply");
        {
            // Inspected under one lock, released before the query below awaits: a guard held
            // across the await would serialize the whole test runtime behind this pane.
            let ops = control.ops.lock().expect("ops");
            assert_eq!(
                ops.iter()
                    .filter(|op| matches!(op, AgentOp::Send { .. }))
                    .count(),
                1,
                "the transcript is not sent twice"
            );
            assert!(ops.iter().any(|op| matches!(op, AgentOp::Wait { .. })));
            assert_eq!(
                ops.iter()
                    .filter(|op| matches!(op, AgentOp::Read { .. }))
                    .count(),
                1,
                "the turn fails on the wait gap instead of reading a reply from the new epoch"
            );
        }
        let roles: Vec<String> =
            sqlx::query_scalar("SELECT role FROM messages WHERE session_key = ? ORDER BY sequence")
                .bind(session.storage_key())
                .fetch_all(&pool)
                .await
                .unwrap();
        assert_eq!(roles, vec!["user".to_owned()], "a gap writes no reply");
    }

    #[tokio::test]
    async fn a_voice_turn_takes_its_revision_baseline_from_the_admission_snapshot() {
        let pool = crate::storage::memory().await.unwrap();
        let control = Arc::new(ScriptedControl {
            read_revision: None,
            events: json!({
                "gap": true,
                "snapshot": [reading("lane-pane", "idle", "rev-9", 5)],
                "afterSequence": 5,
                "instance": "voice-run-1"
            }),
            ..Default::default()
        });
        let profiles =
            ProfileRouter::from_json(r#"[{"channel":42,"pane_session_id":"lane-pane"}]"#);
        let ctx = VoiceTurnContext {
            pool,
            profiles,
            meta_session_id: "meta".into(),
            control: control.clone(),
        };
        let voice_channel = 930_000_000 + u64::from(std::process::id());
        bind(voice_channel, discord_text_session(7, "42"));
        respond_with_speaker(&ctx, voice_channel, Some(99), "[voice] hi")
            .await
            .expect("a snapshot revision is a baseline even when the read carries none");
        let ops = control.ops.lock().expect("ops").clone();
        let wait = ops.iter().find_map(|op| match op {
            AgentOp::Wait {
                after_revision, ..
            } => Some(after_revision.clone()),
            _ => None,
        });
        assert_eq!(wait, Some(Some("rev-9".to_owned())));
    }

    fn reading(session_id: &str, state: &str, revision: &str, sequence: u64) -> Value {
        json!({
            "sessionId": session_id,
            "state": state,
            "stateSource": "screen",
            "tier": "screen",
            "promptId": null,
            "kind": null,
            "screenRevision": revision,
            "stateSince": 0,
            "screenChangedAt": 0,
            "read": false,
            "sequence": sequence
        })
    }

    struct ScriptedControl {
        ops: StdMutex<Vec<AgentOp>>,
        reads: AtomicUsize,
        events: Value,
        wait: Value,
        read_revision: Option<&'static str>,
    }

    impl Default for ScriptedControl {
        fn default() -> Self {
            Self {
                ops: StdMutex::new(Vec::new()),
                reads: AtomicUsize::new(0),
                events: json!({
                    "gap": true,
                    "snapshot": [reading("lane-pane", "idle", "rev-1", 5)],
                    "afterSequence": 5,
                    "instance": "voice-run-1"
                }),
                wait: json!({
                    "gap": false,
                    "observation": reading("lane-pane", "idle", "rev-2", 6),
                    "afterSequence": 6,
                    "instance": "voice-run-1"
                }),
                read_revision: Some("rev-1"),
            }
        }
    }

    #[async_trait]
    impl AgentControl for ScriptedControl {
        async fn execute(&self, _host_id: Option<&str>, op: AgentOp) -> Result<Value> {
            let read = matches!(op, AgentOp::Read { .. });
            let events = matches!(op, AgentOp::Events { .. });
            let wait = matches!(op, AgentOp::Wait { .. });
            self.ops.lock().expect("ops").push(op);
            if read {
                let nth = self.reads.fetch_add(1, Ordering::SeqCst);
                if nth == 0 {
                    let Some(revision) = self.read_revision else {
                        return Ok(json!({ "session": { "history": [] } }));
                    };
                    return Ok(json!({
                        "session": {
                            "screenRevision": revision,
                            "screen": { "text": "earlier line", "revision": revision },
                            "history": ["earlier"]
                        }
                    }));
                }
                return Ok(json!({
                    "session": {
                        "screenRevision": "rev-2",
                        "screen": { "text": "earlier line\nfirst\nsecond", "revision": "rev-2" },
                        "history": ["earlier", "first", "second"]
                    }
                }));
            }
            if events {
                return Ok(self.events.clone());
            }
            if wait {
                return Ok(self.wait.clone());
            }
            Ok(json!({ "ok": true }))
        }
    }
}
