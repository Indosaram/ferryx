//! The carry-over into the supervisor's pane sessions (plan todo 22), run once, at the first hub
//! start that runs them, before the message route takes any message.
//!
//! - **Nothing is deleted.** Old threads, turns, transcript rows, obligations and questions stay
//!   as they are and readable in History. The only change to an old row is that an owner request
//!   carried here is marked `carried`, so the earlier request runner never runs it as well.
//! - **Nothing that may have run runs again.** An owner request whose turn never started runs in
//!   the default session under its own request id. One that may have started (it ran, was cut off,
//!   or a core turn was running for it) becomes `uncertain`: shown to the owner, never handed over.
//! - **Private stays private.** Only what the owner said in a place proven private (the app, a
//!   Telegram private chat, a Slack direct message) reaches his default session; an exchange of a
//!   shared channel, of another person or of a webhook never does, and nothing is carried into a
//!   channel or person session.
//! - **Seeds.** The latest owner exchange of each private surface is stored as a settled message of
//!   the default session, which is what a new conversation of that session starts from. Each open
//!   question of the owner's in a private place becomes such a message under its question id.
//! - **Choice.** The harness and model the core was set to, and the effort of the owner's latest
//!   chat, become the default session's agent, model and effort when a pane can run them.
//! - **Once.** Everything is written in one transaction that ends with the completion row
//!   (`supervisor_carry_over`): a start cut off before the commit left nothing and carries anew, a
//!   start after it carries nothing. A copy of the database is taken first.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use chrono::{DateTime, TimeZone, Utc};
use serde::Serialize;
use sqlx::{SqliteConnection, SqlitePool};

use super::admission::{self, AdmissionError};
use super::core_agent::{CoreSettings, CORE_SETTINGS_KEY};
use super::messages::{
    reply_text, MessageError, MessageState, Origin, Place, Reply, SessionDefaults, MESSAGE_STORE,
};
use super::pane_host::{PaneHost, TurnOutcome};
use super::pane_session::{SessionChoice, DEFAULT_SESSION};
use super::questions::{self, QuestionOption};
use super::ChannelProvider;
use crate::chat::session::SessionKey;
use crate::storage::WriteTx as _;

/// The sender of the messages that carry open questions over.
pub const CARRY_SOURCE: &str = "carry_over";
/// Suffix of the copy of the hub database taken before the carry-over when none was taken before
/// the pane-session migrations (a database that ran them in an earlier build of this branch).
pub const CARRY_BACKUP_SUFFIX: &str = ".before-carry-over";
/// An owner request admitted longer ago than this is not run any more: the earlier hub gave such
/// requests up and asked the owner to send them again.
const RUN_WINDOW_HOURS: i64 = 24;
/// Characters of an owner request an obligation keeps (`obligations::kept_text`).
const KEPT_REQUEST_CHARS: usize = 500;
/// The app surfaces; their requests are the owner's alone.
const APP_CLIENTS: [&str; 4] = ["desktop", "phone", "cli", "mcp"];
/// The app reply address of every carried app message.
const APP_CLIENT: &str = "app";
/// The error the chat store gives a turn a dead generation left running
/// (`supervisor_chat::ops::INTERRUPTED`).
const CHAT_INTERRUPTED: &str = "interrupted";

/// What was carried over and what was not.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CarryReport {
    pub backup: Option<String>,
    pub agent: String,
    pub model: Option<String>,
    pub effort: Option<String>,
    /// Why the saved choice was not taken over, when it was not.
    pub choice_note: Option<String>,
    pub carried: Vec<Carried>,
    pub left: Vec<Left>,
}

/// One message of the default session made from an earlier row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Carried {
    pub request_id: String,
    /// `exchange`, `request` or `question`.
    pub kind: String,
    pub surface: String,
    pub state: MessageState,
}

/// An earlier row that pending work was found in and that no message carries, with the reason.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Left {
    pub what: String,
    pub reason: String,
}

/// Whether the carry-over finished.
pub async fn finished(pool: &SqlitePool) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM supervisor_carry_over)")
        .fetch_one(pool)
        .await
}

/// Carries what the earlier supervisor left over, once; `None` when an earlier start did. Takes a
/// copy of the database first. `host` decides whether the saved agent choice can run in a pane.
pub async fn run(
    pool: &SqlitePool,
    host: &dyn PaneHost,
    defaults: &SessionDefaults,
) -> Result<Option<CarryReport>, MessageError> {
    carry(pool, host, defaults, None).await
}

/// [`run`]; with `stop_after`, a test's crash: the transaction is dropped after that many
/// messages, before anything is committed.
async fn carry(
    pool: &SqlitePool,
    host: &dyn PaneHost,
    defaults: &SessionDefaults,
    stop_after: Option<usize>,
) -> Result<Option<CarryReport>, MessageError> {
    if finished(pool).await? {
        return Ok(None);
    }
    let backup = backup(pool).await?;
    let owner = match admission::installation_owner(pool).await {
        Ok(owner) => Some(owner),
        Err(AdmissionError::Unauthorized(_)) => None,
        Err(error) => return Err(MessageError::new(error.code(), error.to_string())),
    };
    let mut tx = pool.begin_write().await?;
    let done: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM supervisor_carry_over)")
        .fetch_one(&mut *tx)
        .await?;
    if done {
        return Ok(None);
    }
    let (choice, choice_note) = carried_choice(&mut *tx, host, defaults).await?;
    let mut plan = Plan::default();
    plan.requests(&mut *tx, owner.as_deref()).await?;
    plan.questions(&mut *tx, owner.as_deref()).await?;
    plan.app_exchange(&mut *tx, owner.as_deref()).await?;
    plan.chat_exchange(&mut *tx, owner.as_deref()).await?;
    plan.messenger_exchanges(&mut *tx, owner.as_deref()).await?;
    sqlx::query(
        "INSERT INTO supervisor_pane_sessions
            (session, kind, address, title, agent, model, effort, wanted_agent, wanted_model,
             wanted_effort, cwd)
         VALUES (?, 'owner', NULL, ?, ?, ?, ?, ?, ?, ?, ?)
         ON CONFLICT(session) DO NOTHING",
    )
    .bind(DEFAULT_SESSION)
    .bind(crate::locale::text("수퍼바이저", "Supervisor"))
    .bind(&choice.agent)
    .bind(&choice.model)
    .bind(&choice.effort)
    .bind(&choice.agent)
    .bind(&choice.model)
    .bind(&choice.effort)
    .bind(&defaults.cwd)
    .execute(&mut *tx)
    .await?;
    plan.messages.sort_by(|a, b| a.at.cmp(&b.at));
    let mut report = CarryReport {
        backup: backup.map(|path| path.to_string_lossy().into_owned()),
        agent: choice.agent.clone(),
        model: choice.model.clone(),
        effort: choice.effort.clone(),
        choice_note,
        carried: Vec::new(),
        left: plan.left,
    };
    let mut notices = Vec::new();
    for (index, message) in plan.messages.iter().enumerate() {
        if stop_after == Some(index) {
            return Err(MessageError::new(MESSAGE_STORE, "stopped halfway"));
        }
        if let Some(notice) = insert(&mut tx, message).await? {
            notices.push(notice);
        }
        report.carried.push(Carried {
            request_id: message.request_id.clone(),
            kind: message.kind.to_owned(),
            surface: message.surface.clone(),
            state: message.state,
        });
    }
    for (key, text) in &plan.notices {
        let id = crate::chat::reply::enqueue(&mut *tx, key, text, true)
            .await
            .map_err(|error| MessageError::new(MESSAGE_STORE, error.to_string()))?;
        notices.push((id, key.clone()));
    }
    for id in &plan.carried_obligations {
        sqlx::query(
            "UPDATE owner_answer_obligations SET turn_status = 'carried'
              WHERE id = ? AND answered_at IS NULL",
        )
        .bind(id)
        .execute(&mut *tx)
        .await?;
    }
    let report_json = serde_json::to_string(&report)
        .map_err(|error| MessageError::new(MESSAGE_STORE, error.to_string()))?;
    sqlx::query("INSERT INTO supervisor_carry_over (id, backup, report_json) VALUES (1, ?, ?)")
        .bind(&report.backup)
        .bind(report_json)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    for (id, key) in notices {
        // A notice that is not posted now stays in the outbox, whose retry sends it once.
        crate::chat::reply::post_queued(pool, id, &key).await;
    }
    Ok(Some(report))
}

/// The copy of the database the carry-over runs after: the one taken before the pane-session
/// migrations, else a new one. `None` for a database without a file.
async fn backup(pool: &SqlitePool) -> Result<Option<PathBuf>, MessageError> {
    let db = pool.connect_options().get_filename().to_owned();
    if db.as_os_str().is_empty() || db == Path::new(":memory:") {
        return Ok(None);
    }
    let failed = |error: crate::error::HubError| {
        MessageError::new(
            MESSAGE_STORE,
            format!("the hub database was not copied before the carry-over: {error}"),
        )
    };
    let upgrade = crate::storage::pane_sessions_backup(&db);
    let present = tokio::fs::try_exists(&upgrade)
        .await
        .map_err(|error| failed(error.into()))?;
    if present {
        return Ok(Some(upgrade));
    }
    let mut name = db.into_os_string();
    name.push(CARRY_BACKUP_SUFFIX);
    let target = PathBuf::from(name);
    crate::storage::backup_once(pool, &target)
        .await
        .map_err(failed)?;
    Ok(Some(target))
}

/// The pane agent a core harness id names, if any.
fn pane_agent(harness: &str) -> Option<&'static str> {
    match harness.trim().to_ascii_lowercase().as_str() {
        "omo-compatible" | "mhc" | "maho" => Some("maho"),
        "omo" => Some("omo"),
        "claude" | "claude-code" | "claude_code" => Some("claude"),
        "codex" => Some("codex"),
        _ => None,
    }
}

/// The default session's agent, model and effort: the core's saved harness and model and the
/// effort of the owner's latest chat, when a pane can run them; else the defaults, with why.
async fn carried_choice(
    conn: &mut SqliteConnection,
    host: &dyn PaneHost,
    defaults: &SessionDefaults,
) -> Result<(SessionChoice, Option<String>), MessageError> {
    let stored: Option<String> = sqlx::query_scalar("SELECT value FROM hub_meta WHERE key = ?")
        .bind(CORE_SETTINGS_KEY)
        .fetch_optional(&mut *conn)
        .await?;
    let Some(stored) = stored else {
        return Ok((defaults.choice.clone(), None));
    };
    let settings: CoreSettings = match serde_json::from_str(&stored) {
        Ok(settings) => settings,
        Err(error) => {
            let note = format!("the saved core setting is unreadable ({error})");
            return Ok((defaults.choice.clone(), Some(note)));
        }
    };
    let harness = settings.core.harness;
    let Some(agent) = pane_agent(&harness) else {
        let note = format!("the core ran on {harness}, which no pane agent runs");
        return Ok((defaults.choice.clone(), Some(note)));
    };
    let effort: Option<String> = sqlx::query_scalar(
        "SELECT effort_override FROM supervisor_chat_threads
          WHERE parent_thread_id IS NULL AND effort_override IS NOT NULL
            AND (core_harness IS NULL OR core_harness = ?)
          ORDER BY updated_at DESC LIMIT 1",
    )
    .bind(&harness)
    .fetch_optional(&mut *conn)
    .await?;
    let saved = SessionChoice {
        agent: agent.to_owned(),
        model: settings.core.model,
        effort,
    };
    let refused = match host.check_agent(
        &saved.agent,
        saved.model.as_deref(),
        saved.effort.as_deref(),
    ) {
        Ok(()) => return Ok((saved, None)),
        Err(refusal) => refusal,
    };
    if (saved.model.is_some() || saved.effort.is_some())
        && host.check_agent(&saved.agent, None, None).is_ok()
    {
        let note = format!(
            "{} runs with its own model and effort: the saved ones were refused ({refused})",
            saved.agent
        );
        return Ok((SessionChoice::agent(&saved.agent), Some(note)));
    }
    let note = format!(
        "the core's agent {} cannot run in a pane ({refused}); the default session runs {}",
        saved.agent, defaults.choice.agent
    );
    Ok((defaults.choice.clone(), Some(note)))
}

/// Whether a conversation of `adapter` in `channel` is proven to be the owner's alone.
fn private_place(adapter: &str, channel: Option<&str>) -> bool {
    if APP_CLIENTS.contains(&adapter) {
        return true;
    }
    let Some(channel) = channel.filter(|channel| !channel.is_empty()) else {
        return false;
    };
    match adapter {
        // A Telegram group's chat id is negative; a private chat's is the user's own id.
        "telegram" => !channel.starts_with('-'),
        // Slack names direct-message conversations `D...`.
        "slack" => channel.starts_with('D'),
        _ => false,
    }
}

/// The request id an owner request keeps: the app's own id, else the adapter's message id.
fn request_id_of(adapter: &str, source: &str) -> String {
    if APP_CLIENTS.contains(&adapter) || source.starts_with(&format!("{adapter}:")) {
        source.to_owned()
    } else {
        format!("{adapter}:{source}")
    }
}

/// Where the reply of a message of `adapter` in `channel` goes: the app, or the messenger
/// conversation (`None` when no adapter of that name runs in this process).
fn origin_of(adapter: &str, channel: Option<&str>, thread: Option<&str>) -> Option<Origin> {
    if APP_CLIENTS.contains(&adapter) {
        let surface = adapter.parse::<ChannelProvider>().ok()?;
        return Some(Origin {
            surface,
            place: Place::Private,
            reply: Reply::App {
                client: APP_CLIENT.to_owned(),
            },
        });
    }
    let messenger = crate::chat::adapter::adapter_for(adapter)?;
    let channel = channel.filter(|channel| !channel.is_empty())?;
    Some(Origin {
        surface: messenger.provider(),
        place: Place::Private,
        reply: Reply::Messenger {
            session: messenger.notice_session(channel, thread.map(str::to_owned)),
        },
    })
}

fn app_origin(client: &str) -> Origin {
    Origin {
        surface: ChannelProvider::DESKTOP,
        place: Place::Private,
        reply: Reply::App {
            client: client.to_owned(),
        },
    }
}

fn parse_time(text: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(text)
        .map(|at| at.with_timezone(&Utc))
        .unwrap_or(DateTime::<Utc>::MIN_UTC)
}

/// One message of the default session to write.
struct Planned {
    request_id: String,
    sender: (&'static str, String),
    origin: Origin,
    text: String,
    state: MessageState,
    detail: Option<String>,
    result: Option<TurnOutcome>,
    at: DateTime<Utc>,
    kind: &'static str,
    surface: String,
}

#[derive(Default)]
struct Plan {
    messages: Vec<Planned>,
    taken: HashSet<String>,
    left: Vec<Left>,
    /// Owner requests the earlier request runner must not run any more.
    carried_obligations: Vec<i64>,
    /// Notices for messenger conversations whose request is not carried into a session.
    notices: Vec<(SessionKey, String)>,
}

#[derive(sqlx::FromRow)]
struct OpenRequest {
    id: i64,
    adapter: String,
    source_message_id: String,
    channel_id: Option<String>,
    thread_id: Option<String>,
    turn_status: String,
    admitted_at: String,
    request_text: String,
    attempts: i64,
}

#[derive(sqlx::FromRow)]
struct OpenQuestion {
    question_id: String,
    adapter: String,
    channel_id: String,
    thread_id: String,
    missing: String,
    options_json: String,
    created_at: String,
    title: Option<String>,
}

impl Plan {
    fn push(&mut self, message: Planned) {
        if self.taken.insert(message.request_id.clone()) {
            self.messages.push(message);
        }
    }

    fn leave(&mut self, what: String, reason: &str) {
        self.left.push(Left {
            what,
            reason: reason.to_owned(),
        });
    }

    /// The owner's unanswered requests: run when they never started, else shown as unconfirmed.
    async fn requests(
        &mut self,
        conn: &mut SqliteConnection,
        owner: Option<&str>,
    ) -> Result<(), MessageError> {
        let open: Vec<OpenRequest> = sqlx::query_as(
            "SELECT id, adapter, source_message_id, channel_id, thread_id, turn_status,
                    admitted_at, request_text, attempts
               FROM owner_answer_obligations
              WHERE answered_at IS NULL AND answer_outbox_id IS NULL
                AND turn_status IN ('failed', 'queued', 'running', 'unanswered')
              ORDER BY id",
        )
        .fetch_all(&mut *conn)
        .await?;
        if open.is_empty() {
            return Ok(());
        }
        // The turns the earlier core recorded as running when it stopped.
        let running: HashSet<String> = sqlx::query_scalar::<_, String>(
            "SELECT json_extract(value, '$.running.requestId') FROM hub_meta
              WHERE key LIKE 'supervisor_core_scope:%' AND json_valid(value)
                AND json_extract(value, '$.running.requestId') IS NOT NULL",
        )
        .fetch_all(&mut *conn)
        .await?
        .into_iter()
        .collect();
        let cutoff = Utc::now() - chrono::Duration::hours(RUN_WINDOW_HOURS);
        for request in open {
            let what = format!(
                "owner request {} of {}",
                request.source_message_id, request.adapter
            );
            let channel = request.channel_id.as_deref();
            let place = private_place(&request.adapter, channel);
            let origin = origin_of(&request.adapter, channel, request.thread_id.as_deref());
            let (Some(owner), Some(origin), true) = (owner, origin, place) else {
                // Not carried into any session: an open request of a shared channel would need
                // that channel's session, which the stored row does not name. It is not run again
                // either; its conversation is told so.
                if let Some(key) = origin_of(&request.adapter, channel, request.thread_id.as_deref())
                    .and_then(|origin| match origin.reply {
                        Reply::Messenger { session } => Some(session),
                        _ => None,
                    })
                {
                    let text = reply_text(MessageState::Uncertain, None, Some(&upgraded_note()));
                    self.notices.push((key, text));
                }
                self.carried_obligations.push(request.id);
                let reason = if owner.is_none() {
                    "no owner is set"
                } else if !place {
                    "it was asked in a place not proven to be the owner's alone"
                } else {
                    "no messenger of that name runs here"
                };
                self.leave(what, reason);
                continue;
            };
            let request_id = request_id_of(&request.adapter, &request.source_message_id);
            let full: Option<String> = if APP_CLIENTS.contains(&request.adapter.as_str()) {
                sqlx::query_scalar(
                    "SELECT text FROM supervisor_app_transcript
                      WHERE role = 'owner' AND request_id = ?",
                )
                .bind(&request.source_message_id)
                .fetch_optional(&mut *conn)
                .await?
            } else {
                None
            };
            let cut = full.is_none() && request.request_text.chars().count() >= KEPT_REQUEST_CHARS;
            let text = full.unwrap_or(request.request_text.clone());
            let admitted = parse_time(&request.admitted_at);
            let never_started = request.turn_status == "queued"
                && request.attempts == 0
                && !running.contains(&request_id)
                && !running.contains(&request.source_message_id)
                && admitted > cutoff;
            let (state, detail) = if !never_started {
                (MessageState::Uncertain, Some(upgraded_note()))
            } else if cut || text.trim().is_empty() {
                (
                    MessageState::Failed,
                    Some(crate::locale::text(
                        "업그레이드 전에 받은 메시지라 앞부분만 남아 실행하지 않았습니다. 필요하면 다시 보내 주세요",
                        "it came before the upgrade and only its beginning was kept, so it was not run; send it again if it is still needed",
                    )),
                )
            } else {
                (MessageState::Accepted, None)
            };
            self.carried_obligations.push(request.id);
            self.push(Planned {
                request_id,
                sender: ("owner", owner.to_owned()),
                origin,
                text: if text.trim().is_empty() {
                    what.clone()
                } else {
                    text
                },
                state,
                detail,
                result: None,
                at: admitted,
                kind: "request",
                surface: request.adapter.clone(),
            });
        }
        Ok(())
    }

    /// The owner's open questions of private places, as settled messages under their ids.
    async fn questions(
        &mut self,
        conn: &mut SqliteConnection,
        owner: Option<&str>,
    ) -> Result<(), MessageError> {
        let Some(owner) = owner else {
            return Ok(());
        };
        let open: Vec<OpenQuestion> = sqlx::query_as(
            "SELECT question_id, adapter, channel_id, thread_id, missing, options_json,
                    created_at, json_extract(draft_json, '$.work.title') AS title
               FROM supervisor_questions
              WHERE status = 'open' AND owner_principal = ?
              ORDER BY created_at",
        )
        .bind(owner)
        .fetch_all(&mut *conn)
        .await?;
        for question in open {
            let what = format!("open question {}", question.question_id);
            let thread = Some(question.thread_id.as_str()).filter(|thread| !thread.is_empty());
            let origin = origin_of(&question.adapter, Some(&question.channel_id), thread);
            let place = private_place(&question.adapter, Some(&question.channel_id));
            let (Some(origin), true) = (origin, place) else {
                self.leave(
                    what,
                    "it was asked in a place not proven to be the owner's alone; it stays open",
                );
                continue;
            };
            let options: Vec<QuestionOption> = match serde_json::from_str(&question.options_json)
            {
                Ok(options) => options,
                Err(_) => {
                    self.leave(what, "its options are unreadable; it stays open");
                    continue;
                }
            };
            let asked = questions::render(
                &question.question_id,
                &question.missing,
                &options,
                None,
            );
            let title = question.title.unwrap_or_default();
            self.push(Planned {
                request_id: question.question_id.clone(),
                sender: ("internal", CARRY_SOURCE.to_owned()),
                origin,
                text: crate::locale::text(
                    &format!(
                        "업그레이드 전에 주인에게 물은 질문이 아직 답을 기다립니다. 그 일: {title}"
                    ),
                    &format!(
                        "A question asked of the owner before the upgrade still waits for his \
                         answer. The work it is for: {title}"
                    ),
                ),
                state: MessageState::Finished,
                detail: None,
                result: Some(TurnOutcome::Finished {
                    text: asked,
                    truncated: false,
                    usage: None,
                }),
                at: parse_time(&question.created_at),
                kind: "question",
                surface: question.adapter.clone(),
            });
        }
        Ok(())
    }

    /// The app transcript's latest owner message and the reply to it.
    async fn app_exchange(
        &mut self,
        conn: &mut SqliteConnection,
        owner: Option<&str>,
    ) -> Result<(), MessageError> {
        let Some(owner) = owner else {
            return Ok(());
        };
        let last: Option<(i64, String, String, i64)> = sqlx::query_as(
            "SELECT id, request_id, text, created_at FROM supervisor_app_transcript
              WHERE role = 'owner' ORDER BY id DESC LIMIT 1",
        )
        .fetch_optional(&mut *conn)
        .await?;
        let Some((id, request_id, text, created_at)) = last else {
            return Ok(());
        };
        let reply: Option<String> = sqlx::query_scalar(
            "SELECT text FROM supervisor_app_transcript
              WHERE role = 'supervisor' AND id > ? ORDER BY id LIMIT 1",
        )
        .bind(id)
        .fetch_optional(&mut *conn)
        .await?;
        self.exchange(
            request_id,
            owner,
            app_origin(APP_CLIENT),
            text,
            reply.map(Ok),
            Utc.timestamp_millis_opt(created_at)
                .single()
                .unwrap_or(DateTime::<Utc>::MIN_UTC),
            APP_CLIENT,
        );
        Ok(())
    }

    /// The latest owner message of the supervisor chat threads and the reply to it. Delegated
    /// child threads, threads a webhook feeds and threads on a direct harness stay History only.
    async fn chat_exchange(
        &mut self,
        conn: &mut SqliteConnection,
        owner: Option<&str>,
    ) -> Result<(), MessageError> {
        let Some(owner) = owner else {
            return Ok(());
        };
        let core = ferryx_hub_proto::harness::HarnessKind::core()
            .as_str()
            .to_owned();
        let last: Option<(String, String, String, String)> = sqlx::query_as(
            "SELECT t.thread_id, t.request_id, t.content, t.created_at
               FROM supervisor_chat_turns t
               JOIN supervisor_chat_threads h ON h.thread_id = t.thread_id
              WHERE t.role = 'user' AND t.request_id IS NOT NULL AND h.parent_thread_id IS NULL
                AND h.harness_id IN (SELECT id FROM supervisor_harnesses WHERE kind = ?)
                AND h.thread_id NOT IN (SELECT target_id FROM inbound_webhooks
                                         WHERE target_kind = 'supervisor_thread')
              ORDER BY t.created_at DESC LIMIT 1",
        )
        .bind(core)
        .fetch_optional(&mut *conn)
        .await?;
        let Some((thread_id, request_id, content, created_at)) = last else {
            return Ok(());
        };
        let reply: Option<(String, String, Option<String>)> = sqlx::query_as(
            "SELECT content, status, error FROM supervisor_chat_turns
              WHERE thread_id = ? AND role = 'assistant' AND created_at >= ?
              ORDER BY created_at LIMIT 1",
        )
        .bind(&thread_id)
        .bind(&created_at)
        .fetch_optional(&mut *conn)
        .await?;
        let reply = reply.and_then(|(content, status, error)| match status.as_str() {
            "completed" if !content.trim().is_empty() => Some(Ok(content)),
            "cancelled" => Some(Err(None)),
            "error" if error.as_deref() != Some(CHAT_INTERRUPTED) => {
                Some(Err(Some(error.unwrap_or_default())))
            }
            _ => None,
        });
        self.exchange(
            request_id,
            owner,
            app_origin(&thread_id),
            content,
            reply,
            parse_time(&created_at),
            "chat",
        );
        Ok(())
    }

    /// The latest answered owner request of each messenger, in a private place only.
    async fn messenger_exchanges(
        &mut self,
        conn: &mut SqliteConnection,
        owner: Option<&str>,
    ) -> Result<(), MessageError> {
        let Some(owner) = owner else {
            return Ok(());
        };
        type Answered = (
            String,
            String,
            Option<String>,
            Option<String>,
            String,
            String,
            String,
        );
        let answered: Vec<Answered> = sqlx::query_as(
            "SELECT o.adapter, o.source_message_id, o.channel_id, o.thread_id, o.request_text,
                    o.admitted_at, c.text
               FROM owner_answer_obligations o JOIN chat_outbox c ON c.id = o.answer_outbox_id
              WHERE o.answered_at IS NOT NULL
              ORDER BY o.id DESC",
        )
        .fetch_all(&mut *conn)
        .await?;
        let mut seen: HashSet<String> = HashSet::new();
        for (adapter, source, channel, thread, text, admitted_at, reply) in answered {
            if APP_CLIENTS.contains(&adapter.as_str()) || seen.contains(&adapter) {
                continue;
            }
            if !private_place(&adapter, channel.as_deref()) {
                continue;
            }
            let Some(origin) = origin_of(&adapter, channel.as_deref(), thread.as_deref()) else {
                continue;
            };
            seen.insert(adapter.clone());
            self.exchange(
                request_id_of(&adapter, &source),
                owner,
                origin,
                text,
                Some(Ok(reply)),
                parse_time(&admitted_at),
                &adapter,
            );
        }
        Ok(())
    }

    /// One owner exchange as a settled message: finished with its reply, cancelled, failed with
    /// its error, or uncertain when no reply was recorded (the turn may have run).
    #[allow(clippy::too_many_arguments)]
    fn exchange(
        &mut self,
        request_id: String,
        owner: &str,
        origin: Origin,
        text: String,
        reply: Option<Result<String, Option<String>>>,
        at: DateTime<Utc>,
        surface: &str,
    ) {
        if text.trim().is_empty() {
            return;
        }
        let (state, detail, result) = match reply {
            Some(Ok(reply)) => (
                MessageState::Finished,
                None,
                Some(TurnOutcome::Finished {
                    text: reply,
                    truncated: false,
                    usage: None,
                }),
            ),
            Some(Err(None)) => (MessageState::Cancelled, None, Some(TurnOutcome::Stopped)),
            Some(Err(Some(error))) => (
                MessageState::Failed,
                Some(error.clone()),
                Some(TurnOutcome::Failed {
                    code: "CARRIED_FAILURE".to_owned(),
                    message: error,
                }),
            ),
            None => (MessageState::Uncertain, Some(upgraded_note()), None),
        };
        self.push(Planned {
            request_id,
            sender: ("owner", owner.to_owned()),
            origin,
            text,
            state,
            detail,
            result,
            at,
            kind: "exchange",
            surface: surface.to_owned(),
        });
    }
}

/// Why a carried message is not run.
fn upgraded_note() -> String {
    crate::locale::text(
        "수퍼바이저가 업그레이드되는 동안 처리 중이던 메시지입니다",
        "it was being handled while the supervisor was upgraded",
    )
}

/// Writes `message` into the default session. An unconfirmed or failed request of a messenger gets
/// its notice through the outbox in the same transaction (returned, to post after the commit); one
/// of the app is left for the route to deliver. A request id already stored is left alone.
async fn insert(
    conn: &mut SqliteConnection,
    message: &Planned,
) -> Result<Option<(i64, SessionKey)>, MessageError> {
    let origin_json = serde_json::to_string(&message.origin)
        .map_err(|error| MessageError::new(MESSAGE_STORE, error.to_string()))?;
    let result_json = message
        .result
        .as_ref()
        .map(serde_json::to_string)
        .transpose()
        .map_err(|error| MessageError::new(MESSAGE_STORE, error.to_string()))?;
    let told = matches!(message.kind, "request")
        && matches!(message.state, MessageState::Uncertain | MessageState::Failed);
    let post_state = match (&message.origin.reply, message.state) {
        (Reply::Silent, _) => "none",
        (_, MessageState::Accepted) => "pending",
        (_, _) if told => "pending",
        _ => "none",
    };
    let inserted = sqlx::query(
        "INSERT INTO supervisor_messages
            (request_id, session, sender_kind, sender, origin_json, origin_address, text, state,
             detail, result_json, post_state, settled_at, seq)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?,
                 CASE WHEN ? THEN strftime('%Y-%m-%dT%H:%M:%fZ','now') END,
                 (SELECT COALESCE(MAX(seq), 0) + 1 FROM supervisor_messages))
         ON CONFLICT(request_id) DO NOTHING",
    )
    .bind(&message.request_id)
    .bind(DEFAULT_SESSION)
    .bind(message.sender.0)
    .bind(&message.sender.1)
    .bind(origin_json)
    .bind(message.origin.address())
    .bind(&message.text)
    .bind(message.state.as_str())
    .bind(&message.detail)
    .bind(result_json)
    .bind(post_state)
    .bind(message.state.is_final())
    .execute(&mut *conn)
    .await?;
    if inserted.rows_affected() == 0 || !told {
        return Ok(None);
    }
    let Reply::Messenger { session } = &message.origin.reply else {
        return Ok(None);
    };
    let text = reply_text(message.state, None, message.detail.as_deref());
    let outbox_id = crate::chat::reply::enqueue(&mut *conn, session, &text, true)
        .await
        .map_err(|error| MessageError::new(MESSAGE_STORE, error.to_string()))?;
    sqlx::query(
        "UPDATE supervisor_messages SET post_state = 'posted', outbox_id = ? WHERE request_id = ?",
    )
    .bind(outbox_id)
    .bind(&message.request_id)
    .execute(&mut *conn)
    .await?;
    Ok(Some((outbox_id, session.clone())))
}

#[cfg(test)]
mod tests;
