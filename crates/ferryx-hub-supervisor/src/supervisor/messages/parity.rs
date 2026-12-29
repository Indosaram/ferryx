//! What origin/main's conversation turn did around a message that the pane route keeps doing
//! (the parity rows of the supervisor pane session plan): the owner's own words teach owner
//! memory, an owner's messenger message holds an answer obligation, a reply is checked against
//! what the turn's own tool calls stored, a failed reply repeats the question the message
//! answered, every turn is logged as a conversation model call, a failed agent hands the message
//! to the owner's fallback agent, and messenger turns are written to the chat transcript.

use serde::{Deserialize, Serialize};

use super::*;
use crate::chat::turn_outcome;
use crate::supervisor::admission::SubmitOutcome;
use crate::supervisor::obligations;
use crate::supervisor::turns::TurnRecord;

/// What a fallback's request id adds to the failed message's.
const FALLBACK_SUFFIX: &str = ":fallback";
/// The `hub_meta` key prefix of a running fallback, by the fallback's request id.
const FALLBACK_KEY: &str = "pane-fallback:";

/// The request id of the message a resume or a fallback answers again.
pub(super) fn source_of(request_id: &str) -> &str {
    let first = resume::first_of(request_id);
    first.strip_suffix(FALLBACK_SUFFIX).unwrap_or(first)
}

/// The owner's messenger conversation a row came from: its surface and chat.
fn owner_messenger(row: &Row) -> Option<(String, ChannelProvider, SessionKey)> {
    let Sender::Owner(owner) = row.sender() else {
        return None;
    };
    match row.origin().ok()? {
        Origin {
            surface,
            reply: Reply::Messenger { session },
            ..
        } => Some((owner, surface, session)),
        _ => None,
    }
}

/// A fallback agent answering a message the session's agent failed: kept in `hub_meta` until
/// its turn settles, so a restart still puts the session back and says who answered.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Fallback {
    session: String,
    /// The agent that failed.
    from: String,
    /// The fallback agent.
    to: String,
    /// What the session ran before, restored once the fallback answered.
    original: SessionChoice,
}

impl Fallback {
    fn note(&self) -> String {
        crate::locale::text(
            &format!("{}이(가) 답하지 못해 {}이(가) 대신 답했습니다.", self.from, self.to),
            &format!("{} did not answer; {} answered.", self.from, self.to),
        )
    }
}

/// What a settle shows besides the turn's own words, read before its transaction.
#[derive(Debug, Default)]
pub(super) struct Checked {
    /// The finished reply rendered from what the turn stored (`owner_reply::finish_reply`).
    body: Option<String>,
    /// Added to a failed reply: what the message had already set going.
    kept: Option<String>,
    /// The fallback this turn ran as.
    fallback: Option<Fallback>,
}

impl Checked {
    /// `shown` as its origin is told it.
    pub(super) fn apply(&self, shown: TurnOutcome) -> TurnOutcome {
        match shown {
            TurnOutcome::Finished {
                text,
                truncated,
                usage,
            } => {
                let text = self.body.clone().unwrap_or(text);
                let text = match &self.fallback {
                    Some(fallback) if !turn_outcome::is_explicit_silence(&text) => {
                        format!("{}\n\n{text}", fallback.note())
                    }
                    _ => text,
                };
                TurnOutcome::Finished {
                    text,
                    truncated,
                    usage,
                }
            }
            TurnOutcome::Failed { code, message } => TurnOutcome::Failed {
                message: match &self.kept {
                    Some(kept) => format!("{message}\n{kept}"),
                    None => message,
                },
                code,
            },
            other => other,
        }
    }
}

impl Messages {
    /// What a newly stored message starts besides its turn. Only the owner's own first copy of a
    /// message counts: a resume, a fallback, a repeated request id, another person, a webhook and
    /// a hub event never teach and never open an obligation, and words he forwarded or quoted
    /// never teach.
    pub(super) async fn after_store(&self, row: &Row) {
        let Sender::Owner(owner) = row.sender() else {
            return;
        };
        if source_of(&row.request_id) != row.request_id {
            return;
        }
        let Ok(origin) = row.origin() else {
            return;
        };
        if !row.quoted && crate::supervisor::memory::learns_from(origin.surface) {
            let receipt = crate::supervisor::memory::queue_owner_text(
                &self.pool,
                &owner,
                origin.surface,
                &row.request_id,
                None,
                &row.text,
            )
            .await;
            tracing::debug!(request = %row.request_id, %receipt, "owner words queued for learning");
        }
        // The app shows its pane while the turn runs; a messenger gets holding and progress lines.
        if let Reply::Messenger { session } = &origin.reply {
            let conversation = session.storage_key();
            let request = obligations::OwnerRequest {
                adapter: origin.surface.as_str(),
                conversation_id: &conversation,
                source_message_id: &row.request_id,
                channel_id: Some(&session.channel_id),
                thread_id: session.thread_id.as_deref(),
                text: &row.text,
                resume: None,
            };
            // The route settles the obligation itself ([`Self::answer_obligations`]).
            drop(obligations::open_and_arm(&self.pool, &request).await);
        }
    }

    /// The owner's messenger message `row` was typed: its holding lines say it runs.
    pub(super) async fn obligation_running(&self, row: &Row) {
        if let Some((_, surface, _)) = owner_messenger(row) {
            obligations::note_status(
                &self.pool,
                surface.as_str(),
                source_of(&row.request_id),
                "running",
            )
            .await;
        }
    }

    /// The route posted the reply of each owner messenger message in `rows`: its obligation is
    /// answered, so no holding line follows and nothing answers it a second time.
    pub(super) async fn answer_obligations(&self, rows: &[Row]) {
        for row in rows {
            let Some((_, surface, _)) = owner_messenger(row) else {
                continue;
            };
            let answered =
                obligations::answered_by_route(&self.pool, surface.as_str(), source_of(&row.request_id));
            if let Err(error) = answered.await {
                tracing::warn!(%error, request = %row.request_id, "an owner answer obligation was not closed");
            }
        }
    }

    /// The reply of `leader`'s turn checked against `record`, what its own tool calls stored, as
    /// origin/main's owner turns were: a claim of started work with nothing stored is corrected,
    /// and a failure says what was already registered so it is not sent again. Also the fallback
    /// this turn ran as.
    pub(super) async fn checked(
        &self,
        leader: &Row,
        outcome: &TurnOutcome,
        record: Option<&TurnRecord>,
    ) -> Checked {
        let fallback = match read_fallback(&self.pool, &leader.request_id).await {
            Ok(fallback) => fallback,
            Err(error) => {
                tracing::warn!(%error, request = %leader.request_id, "a fallback record was not read");
                None
            }
        };
        let mut checked = Checked {
            fallback,
            ..Checked::default()
        };
        let (Some((owner, surface, session)), Some(record)) = (owner_messenger(leader), record)
        else {
            return checked;
        };
        let thread = session
            .thread_id
            .as_deref()
            .map(|thread| (session.channel_id.as_str(), thread));
        let pool = &self.pool;
        match outcome {
            TurnOutcome::Finished { text, .. } => {
                let rendered = crate::chat::owner_reply::finish_reply(
                    pool,
                    &owner,
                    text,
                    record.clone(),
                    surface,
                    thread,
                )
                .await;
                if !rendered.trim().is_empty() && rendered != text.trim() {
                    checked.body = Some(rendered);
                }
            }
            TurnOutcome::Failed { .. } => {
                if let Some(kept) = kept_line(record) {
                    let text = crate::chat::owner_reply::finish_reply(
                        pool,
                        &owner,
                        &kept,
                        record.clone(),
                        surface,
                        thread,
                    );
                    checked.kept = Some(text.await);
                }
            }
            _ => {}
        }
        checked
    }

    /// Logs `leader`'s turn as one conversation model call, which also tells role health how the
    /// supervisor's role fares, as origin/main's core turns did.
    pub(super) async fn log_call(
        &self,
        leader: &Row,
        outcome: &TurnOutcome,
        harness: &str,
        session: Option<&SessionRow>,
    ) {
        let prompt = leader.handed_text.as_deref().unwrap_or(&leader.text);
        let cause = crate::usage::current_cause()
            .unwrap_or_else(|| crate::usage::CallCause::new("conversation"));
        let mut call = crate::usage::ModelCall::start("conversation", prompt, Some(cause));
        call.provider = (!harness.is_empty()).then(|| harness.to_owned());
        call.model = session.and_then(|row| row.current.model.clone());
        call.outcome = match outcome {
            TurnOutcome::Finished { .. } => "ok",
            TurnOutcome::Stopped => "cancelled",
            _ => "failed",
        }
        .to_owned();
        if let TurnOutcome::Finished {
            usage: Some(total), ..
        } = outcome
        {
            call.usage.total = Some(*total);
        }
        call.ms = chrono::DateTime::parse_from_rfc3339(&leader.accepted_at)
            .ok()
            .and_then(|accepted| {
                u64::try_from((chrono::Utc::now() - accepted.with_timezone(&chrono::Utc)).num_milliseconds())
                    .ok()
            })
            .unwrap_or_default();
        let runtime = self.sessions.runtime();
        if let Err(error) = crate::usage::record_call(&self.pool, runtime.roles(), &call).await {
            tracing::warn!(%error, request = %leader.request_id, "a conversation turn was not logged");
        }
    }

    /// Hands `leader`'s failed message to the owner's fallback agent when he set one and the
    /// session's agent is not it already: the session is switched to it and the message (with
    /// what was steered into it) is stored again under `<id>:fallback`, answered by its turn.
    /// Nothing falls back for a turn that did something (it could repeat it), whose outcome is
    /// unknown, that a limit or fence refused, that was itself a fallback, or that is not a
    /// person's message. `None` leaves the failure to the resume ladder.
    pub(super) async fn fall_back(
        &self,
        leader: &Row,
        outcome: &TurnOutcome,
        record: Option<&TurnRecord>,
        session: Option<&SessionRow>,
    ) -> Option<Fallback> {
        let TurnOutcome::Failed { code, message } = outcome else {
            return None;
        };
        if code == MESSAGE_HELD
            || message.contains(turn_outcome::DENIAL_LIMIT)
            || leader.request_id.contains(FALLBACK_SUFFIX)
            || record.is_some_and(|record| {
                record.acted || record.queued || record.submit_attempted() || !record.corrected.is_empty()
            })
        {
            return None;
        }
        let principal = match leader.sender() {
            Sender::Owner(principal) | Sender::Person(principal) => principal,
            Sender::Webhook(_) | Sender::Internal(_) => return None,
        };
        let session = session?;
        let settings = match crate::supervisor::core_agent::load_settings(&self.pool).await {
            Ok(settings) => settings?,
            Err(error) => {
                tracing::warn!(%error, "the fallback setting was not read");
                return None;
            }
        };
        let chosen = settings.fallback?;
        let choice = SessionChoice {
            agent: ferryx_hub_proto::harness::pane_agent(&chosen.harness),
            model: chosen.model,
            effort: None,
        };
        if choice.agent == session.current.agent && choice.model == session.current.model {
            return None;
        }
        let label = |choice: &SessionChoice| match &choice.model {
            Some(model) => format!("{} ({model})", choice.agent),
            None => choice.agent.clone(),
        };
        let fallback = Fallback {
            session: session.session.clone(),
            from: label(&session.current),
            to: label(&choice),
            original: session.wanted.clone(),
        };
        let request_id = format!("{}{FALLBACK_SUFFIX}", leader.request_id);
        let handed = async {
            write_fallback(&self.pool, &request_id, &fallback).await?;
            self.sessions.choose(&session.session, &choice).await?;
            let steered: Vec<String> = sqlx::query_scalar(
                "SELECT text FROM supervisor_messages
                  WHERE joined = ? AND sender_kind != 'internal' ORDER BY seq",
            )
            .bind(&leader.request_id)
            .fetch_all(&self.pool)
            .await?;
            let mut text = leader.text.clone();
            for added in steered {
                text.push_str("\n\n");
                text.push_str(&added);
            }
            let submission = Submission {
                request_id: request_id.clone(),
                sender: SenderIn::Person(principal),
                origin: leader.origin()?,
                text,
                session: (leader.sender_kind == "owner").then(|| leader.session.clone()),
                cwd: None,
            };
            if leader.quoted {
                self.submit_quoted(submission).await
            } else {
                self.submit(submission).await
            }
        };
        match handed.await {
            Ok(_) => Some(fallback),
            Err(error) => {
                tracing::warn!(%error, request = %leader.request_id, "the fallback agent was not given the message");
                if let Err(error) = self.sessions.choose(&session.session, &fallback.original).await {
                    tracing::warn!(%error, "the session's agent was not put back after a failed fallback");
                }
                if let Err(error) = clear_fallback(&self.pool, &request_id).await {
                    tracing::warn!(%error, "a fallback record was not removed");
                }
                None
            }
        }
    }

    /// The fallback `checked` ran as answered: its session gets its own agent back.
    pub(super) async fn end_fallback(&self, leader: &Row, checked: &Checked) {
        let Some(fallback) = &checked.fallback else {
            return;
        };
        if let Err(error) = self.sessions.choose(&fallback.session, &fallback.original).await {
            tracing::warn!(%error, session = %fallback.session, "the session's agent was not put back after its fallback");
            return;
        }
        if let Err(error) = clear_fallback(&self.pool, &leader.request_id).await {
            tracing::warn!(%error, "a fallback record was not removed");
        }
    }
}

/// What the owner is told after a failed turn that had set something going, as origin/main's
/// `started_anyway`: `None` when it set nothing going.
pub(super) fn kept_line(record: &TurnRecord) -> Option<String> {
    let started = record.outcomes.iter().any(|outcome| {
        matches!(
            outcome,
            SubmitOutcome::Admitted(_) | SubmitOutcome::AwaitingOwner(_)
        )
    });
    let shown = started || !record.corrected.is_empty();
    if !shown && !record.queued {
        return None;
    }
    Some(if shown {
        crate::locale::text(
            "그래도 이 메시지로 아래 작업은 이미 등록됐으니 다시 보내지 마세요.",
            "What this message had already set going is below, so do not send it again.",
        )
    } else {
        crate::locale::text(
            "그래도 이 메시지의 작업은 이미 백로그에 있으니 다시 보내지 마세요.",
            "What this message asked for is already in the backlog, so do not send it again.",
        )
    })
}

/// The open question the owner's failed message `row` answered ([`questions::note_answer`]),
/// as he reads it again, so his next message may answer it: origin/main's failure notice did.
pub(super) async fn asked_again(
    conn: &mut SqliteConnection,
    row: &Row,
    state: MessageState,
) -> Result<Option<String>, MessageError> {
    if !matches!(state, MessageState::Failed | MessageState::Uncertain) {
        return Ok(None);
    }
    let Some((_, surface, _)) = owner_messenger(row) else {
        return Ok(None);
    };
    let source = source_of(&row.request_id);
    let Some(question) = questions::answered_again(&mut *conn, surface.as_str(), source).await?
    else {
        return Ok(None);
    };
    Ok(Some(questions::render_stored(&mut *conn, &question).await?))
}

/// A row whose message went to the fallback agent: its reply is the fallback's.
pub(super) async fn passed_on(conn: &mut SqliteConnection, row: &Row) -> Result<(), MessageError> {
    sqlx::query("UPDATE supervisor_messages SET post_state = 'merged' WHERE request_id = ?")
        .bind(&row.request_id)
        .execute(&mut *conn)
        .await?;
    Ok(())
}

/// Writes the messenger exchange of `row` to the chat transcript (`messages`), keyed by its
/// conversation, as origin/main's turns did: history, `/omo-undo`, `/omo-retry` and the
/// dashboard's session view read it.
pub(super) async fn transcribe(
    conn: &mut SqliteConnection,
    row: &Row,
    key: &SessionKey,
    reply: &str,
) -> Result<(), MessageError> {
    let store = |error: crate::error::HubError| MessageError::new(MESSAGE_STORE, error.to_string());
    let key = key.storage_key();
    if row.sender_kind != "internal" {
        crate::chat::transcript::record_in(&mut *conn, &key, "user", &row.text)
            .await
            .map_err(store)?;
    }
    if turn_outcome::is_explicit_silence(reply) {
        return Ok(());
    }
    crate::chat::transcript::record_in(&mut *conn, &key, "assistant", reply)
        .await
        .map_err(store)?;
    Ok(())
}

async fn read_fallback(pool: &SqlitePool, request_id: &str) -> Result<Option<Fallback>, MessageError> {
    let stored: Option<String> = sqlx::query_scalar("SELECT value FROM hub_meta WHERE key = ?")
        .bind(format!("{FALLBACK_KEY}{request_id}"))
        .fetch_optional(pool)
        .await?;
    stored
        .map(|json| serde_json::from_str(&json))
        .transpose()
        .map_err(|error| MessageError::new(MESSAGE_STORE, error.to_string()))
}

async fn write_fallback(
    pool: &SqlitePool,
    request_id: &str,
    fallback: &Fallback,
) -> Result<(), MessageError> {
    let json = serde_json::to_string(fallback)
        .map_err(|error| MessageError::new(MESSAGE_STORE, error.to_string()))?;
    sqlx::query("INSERT OR REPLACE INTO hub_meta(key, value) VALUES(?, ?)")
        .bind(format!("{FALLBACK_KEY}{request_id}"))
        .bind(json)
        .execute(pool)
        .await?;
    Ok(())
}

async fn clear_fallback(pool: &SqlitePool, request_id: &str) -> Result<(), MessageError> {
    sqlx::query("DELETE FROM hub_meta WHERE key = ?")
        .bind(format!("{FALLBACK_KEY}{request_id}"))
        .execute(pool)
        .await?;
    Ok(())
}

