//! The answers of turns an agent started itself. An agent that moves long work to the background
//! ends its turn (often with `NO_REPLY`) and, once the work ends, starts a turn of its own to say
//! the result. No message runs that turn, so its text would stay in the pane: it is delivered here
//! to the conversation of the message it belongs to (the daemon says which, from the transcript's
//! background notices), or of the session's last message when no message's work explains it.
//!
//! Each answer is stored as a settled message of its own, keyed by the daemon's id of the text,
//! in the transaction that queues its reply: a restart, a handover or a pane resumed on the same
//! conversation finds it stored and posts nothing twice. It is posted as an ordinary reply
//! ([`post`]): the same redaction, report rules and places; `NO_REPLY` and empty text post
//! nothing. A turn someone typed into the pane himself, or one the daemon cannot account for, is
//! shown only in the owner's app. Nothing is delivered for a turn that was stopped, or after Stop.
use std::time::Instant;

use super::*;
use crate::chat::turn_outcome;
use crate::supervisor::pane_host::LaterAnswer;
use crate::supervisor::transcript::{self, Role};

/// The prefix of the request id an answer is stored under.
const LATER_PREFIX: &str = "agent-turn:";

/// How often one session's conversation is asked for new answers.
const LATER_EVERY: Duration = Duration::from_secs(15);

impl Messages {
    /// Delivers the new answers of every session whose last message ran and settled within the
    /// last six hours; a session is asked at most every [`LATER_EVERY`].
    pub(super) async fn deliver_later_answers(&self) -> Result<(), MessageError> {
        let lasts: Vec<Row> = sqlx::query_as(&format!(
            "SELECT {COLUMNS} FROM supervisor_messages m
              WHERE typed_at IS NOT NULL AND settled_at IS NOT NULL
                AND settled_at > strftime('%Y-%m-%dT%H:%M:%fZ', 'now', '-6 hours')
                AND seq = (SELECT MAX(seq) FROM supervisor_messages o
                            WHERE o.session = m.session AND o.typed_at IS NOT NULL)"
        ))
        .fetch_all(&self.pool)
        .await?;
        for last in lasts {
            let due = {
                let mut asked = self
                    .later_asked
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                let now = Instant::now();
                let due = asked
                    .get(&last.session)
                    .is_none_or(|at| now.duration_since(*at) >= LATER_EVERY);
                if due {
                    asked.insert(last.session.clone(), now);
                }
                due
            };
            if !due {
                continue;
            }
            if let Err(error) = self.deliver_later_of(&last).await {
                tracing::warn!(session = %last.session, %error, "the answers of turns an agent started itself were not delivered; tried again");
            }
        }
        Ok(())
    }

    /// Delivers the new answers of the conversation of `last`, the session's last message that
    /// ran, under the session's step lock.
    pub(super) async fn deliver_later_of(&self, last: &Row) -> Result<(), MessageError> {
        let lock = self.step_lock(&last.session);
        let _held = lock.lock().await;
        let host = Arc::clone(self.sessions.launcher().host());
        let answers = host
            .later_answers(&last.request_id)
            .await
            .map_err(|error| MessageError::new(&error.code, error.message))?;
        let mut posted = Vec::new();
        let mut stored = false;
        for answer in answers {
            if let Some(queued) = self.store_later(last, &answer).await? {
                stored = true;
                posted.extend(queued);
            }
        }
        if stored {
            self.after_commit(&last.session, posted).await?;
        }
        Ok(())
    }

    /// Stores `answer` and queues its reply, once. Returns `None` when nothing was stored: already
    /// delivered, silent, stopped, or with no place it may go.
    async fn store_later(
        &self,
        last: &Row,
        answer: &LaterAnswer,
    ) -> Result<Option<Option<(i64, SessionKey)>>, MessageError> {
        if answer.text.trim().is_empty() || turn_outcome::is_explicit_silence(&answer.text) {
            return Ok(None);
        }
        let target = match &answer.request_id {
            Some(id) if *id != last.request_id => match self.row(id).await? {
                Some(row) if row.session == last.session => row,
                _ => return Ok(None),
            },
            _ => last.clone(),
        };
        // Stop reached a turn of this conversation at or after the message: its work is ended,
        // and nothing it would still say is posted. Text from before the message ran is not its.
        let (stopped, before): (bool, bool) = sqlx::query_as(
            "SELECT
                EXISTS (SELECT 1 FROM supervisor_messages o
                         WHERE o.session = t.session AND o.seq >= t.seq
                           AND (o.stopping_at IS NOT NULL
                                OR (o.state = 'cancelled' AND o.typed_at IS NOT NULL))),
                COALESCE(? <= CAST((julianday(t.typed_at) - 2440587.5) * 86400000 AS INTEGER), 1)
               FROM supervisor_messages t WHERE t.request_id = ?",
        )
        .bind(i64::try_from(answer.at_ms).unwrap_or(i64::MAX))
        .bind(&target.request_id)
        .fetch_one(&self.pool)
        .await?;
        if stopped || before {
            return Ok(None);
        }
        let mut origin = target.origin()?;
        if matches!(origin.reply, Reply::Silent) {
            return Ok(None);
        }
        if !answer.outside && !matches!(origin.reply, Reply::App { .. }) {
            // Perhaps the owner's own turn: never posted to a messenger or a channel, only shown
            // in his app, and only in his own sessions.
            let kind: Option<String> =
                sqlx::query_scalar("SELECT kind FROM supervisor_pane_sessions WHERE session = ?")
                    .bind(&target.session)
                    .fetch_optional(&self.pool)
                    .await?;
            if kind.as_deref() != Some(SessionKind::Owner.as_str()) {
                return Ok(None);
            }
            origin = Origin {
                surface: ChannelProvider::DESKTOP,
                place: Place::Private,
                reply: Reply::App {
                    client: transcript::APP_CHANNEL.to_owned(),
                },
            };
        }
        let origin_json = serde_json::to_string(&origin)
            .map_err(|error| MessageError::new(MESSAGE_STORE, error.to_string()))?;
        let outcome = TurnOutcome::Finished {
            text: answer.text.clone(),
            truncated: false,
            usage: None,
        };
        let result_json = serde_json::to_string(&outcome)
            .map_err(|error| MessageError::new(MESSAGE_STORE, error.to_string()))?;
        let request_id = format!("{LATER_PREFIX}{}", answer.answer_id);
        let mut tx = self.pool.begin().await?;
        let inserted = sqlx::query(&format!(
            "INSERT INTO supervisor_messages
                (request_id, session, sender_kind, sender, origin_json, origin_address, text,
                 state, result_json, post_state, settled_at, seq)
             VALUES (?, ?, 'internal', 'agent', ?, ?, '', 'finished', ?, 'none', {NOW},
                     (SELECT COALESCE(MAX(seq), 0) + 1 FROM supervisor_messages))
             ON CONFLICT(request_id) DO NOTHING"
        ))
        .bind(&request_id)
        .bind(&target.session)
        .bind(&origin_json)
        .bind(origin.address())
        .bind(&result_json)
        .execute(&mut *tx)
        .await?;
        if inserted.rows_affected() == 0 {
            return Ok(None);
        }
        let row: Row = sqlx::query_as(&format!(
            "SELECT {COLUMNS} FROM supervisor_messages WHERE request_id = ?"
        ))
        .bind(&request_id)
        .fetch_one(&mut *tx)
        .await?;
        if matches!(&origin.reply, Reply::App { client } if client == transcript::APP_CHANNEL) {
            // The owner's app conversation reads its transcript.
            transcript::insert(
                &mut tx,
                Role::Supervisor,
                &answer.text,
                &[],
                &request_id,
                transcript::now_ms(),
            )
            .await
            .map_err(|error| MessageError::new(MESSAGE_STORE, error.message))?;
        }
        let queued = post(
            &mut tx,
            &row,
            MessageState::Finished,
            Some(&outcome),
            None,
            None,
            &mut HashSet::new(),
        )
        .await?;
        tx.commit().await?;
        Ok(Some(queued))
    }
}
