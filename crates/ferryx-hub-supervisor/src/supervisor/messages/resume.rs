//! The hub's resume ladder for a failed messenger turn, as origin/main ran it for owner turns
//! (`chat/slack_turn.rs` `schedule_resume_for`, `queue_next_resume`, `record_ambiguous`): a
//! definite failure is resumed after 5, 15, 30, 60 and 120 minutes (a usage limit waits for the
//! reset its error names, at most a day, else 30 minutes first), each resume a message of the same
//! sender in the same place; the last failing too ends the ladder. A turn whose outcome cannot be
//! known may have had effects and is never replayed: it is recorded for the owner's retry card.
//! The ladder lives in `owner_turn_attempts`, keyed by the supervisor session and the first
//! message's request id.

use super::*;
use crate::chat::turn_outcome;

/// Release delays of the resumes of one message, in minutes.
pub const RESUME_LADDER_MINUTES: [i64; 5] = [5, 15, 30, 60, 120];
/// First release of a turn that failed on a usage limit with no reset time in its error.
pub const USAGE_LIMIT_FIRST_RESUME_MINUTES: i64 = 30;
/// The longest usage-limit reset read from an error that the ladder waits for.
const USAGE_RESET_CAP_HOURS: i64 = 24;
/// What a resume's request id adds to the first message's: `<first>:resume:<n>`.
pub(super) const RESUME_SUFFIX: &str = ":resume:";
/// Sentinel at the head of a resume's text, as on origin/main.
pub const RESUME_MARKER: &str = "[hub resume]";

/// What became of a settled message on its ladder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Rung {
    /// Resume number `attempt` is released after `minutes`.
    Queued { attempt: i64, minutes: i64 },
    /// The last resume failed too.
    Exhausted { attempts: i64 },
    /// Nothing to add to the reply.
    None,
}

/// The request id of the first message of a resume chain.
pub(super) fn first_of(request_id: &str) -> &str {
    request_id
        .split_once(RESUME_SUFFIX)
        .map_or(request_id, |(first, _)| first)
}

/// Whether `row` is on a ladder: a person's (the owner's included) message from a messenger.
fn laddered(row: &Row) -> bool {
    matches!(row.sender(), Sender::Owner(_) | Sender::Person(_))
        && matches!(
            row.origin(),
            Ok(Origin {
                reply: Reply::Messenger { .. },
                ..
            })
        )
}

/// Moves the ladder of `leader` for its turn's `outcome`, in the settle transaction.
pub(super) async fn record(
    conn: &mut SqliteConnection,
    leader: &Row,
    outcome: &TurnOutcome,
    now: chrono::DateTime<chrono::Utc>,
) -> Result<Rung, MessageError> {
    if !laddered(leader) {
        return Ok(Rung::None);
    }
    let first = first_of(&leader.request_id);
    match outcome {
        TurnOutcome::Finished { .. } => {
            sqlx::query(
                "UPDATE owner_turn_attempts SET state = 'answered', next_at = NULL
                  WHERE session_key = ? AND owner_turn = ? AND state = 'pending'",
            )
            .bind(&leader.session)
            .bind(first)
            .execute(&mut *conn)
            .await?;
            Ok(Rung::None)
        }
        // A refusal (a limit, a stop, a fence) is told with its reason; nothing to resume.
        TurnOutcome::Failed { code, .. } if code == MESSAGE_HELD => Ok(Rung::None),
        TurnOutcome::Failed { message, .. } if message.contains(turn_outcome::DENIAL_LIMIT) => {
            Ok(Rung::None)
        }
        TurnOutcome::Failed { code, message } => {
            queue_next(conn, leader, first, &format!("{code}: {message}"), now).await
        }
        TurnOutcome::Unknown { reason } => {
            let note: String = reason
                .clone()
                .unwrap_or_default()
                .chars()
                .take(500)
                .collect();
            sqlx::query(
                "INSERT INTO owner_turn_attempts(owner_turn, session_key, attempt, failure, next_at, state)
                 VALUES(?, ?, 0, ?, NULL, 'ambiguous')
                 ON CONFLICT(session_key, owner_turn) DO UPDATE SET
                   state = 'ambiguous', failure = excluded.failure, next_at = NULL,
                   -- The resume the owner's retry releases gets a request id of its own.
                   attempt = owner_turn_attempts.attempt + 1
                 WHERE owner_turn_attempts.state = 'pending'",
            )
            .bind(first)
            .bind(&leader.session)
            .bind(note)
            .execute(&mut *conn)
            .await?;
            Ok(Rung::None)
        }
        TurnOutcome::Stopped | TurnOutcome::PaneGone | TurnOutcome::Running => Ok(Rung::None),
    }
}

async fn queue_next(
    conn: &mut SqliteConnection,
    leader: &Row,
    first: &str,
    failure: &str,
    now: chrono::DateTime<chrono::Utc>,
) -> Result<Rung, MessageError> {
    let note: String = failure.chars().take(500).collect();
    let row: Option<(i64, String)> = sqlx::query_as(
        "SELECT attempt, state FROM owner_turn_attempts WHERE session_key = ? AND owner_turn = ?",
    )
    .bind(&leader.session)
    .bind(first)
    .fetch_optional(&mut *conn)
    .await?;
    let done = match row {
        Some((attempt, state)) if state == "pending" => attempt,
        Some(_) => return Ok(Rung::None),
        None => 0,
    };
    let Some(wait) = resume_delay(done, failure, now) else {
        sqlx::query(
            "UPDATE owner_turn_attempts SET state = 'exhausted', failure = ?, next_at = NULL
              WHERE session_key = ? AND owner_turn = ? AND state = 'pending'",
        )
        .bind(&note)
        .bind(&leader.session)
        .bind(first)
        .execute(&mut *conn)
        .await?;
        return Ok(Rung::Exhausted { attempts: done });
    };
    sqlx::query(
        "INSERT INTO owner_turn_attempts(owner_turn, session_key, attempt, failure, next_at, state)
         VALUES(?, ?, ?, ?, ?, 'pending')
         ON CONFLICT(session_key, owner_turn) DO UPDATE SET
           attempt = excluded.attempt, failure = excluded.failure, next_at = excluded.next_at,
           state = 'pending'",
    )
    .bind(first)
    .bind(&leader.session)
    .bind(done + 1)
    .bind(&note)
    .bind((now + wait).to_rfc3339())
    .execute(&mut *conn)
    .await?;
    Ok(Rung::Queued {
        attempt: done + 1,
        minutes: ((wait.num_seconds() + 59) / 60).max(1),
    })
}

/// The owner's Retry of the message `request_id` whose outcome could not be known (a resume's id
/// names its first message): puts it back on its ladder, released at the next step. Only a row
/// still `ambiguous` is claimed, in one statement, so a second press, a press racing the route's
/// own release, or a press of a message that is already on the ladder runs nothing twice.
/// `false` when it is not waiting for a retry (already retried, answered, or never uncertain).
pub async fn claim_retry(pool: &SqlitePool, request_id: &str) -> Result<bool, sqlx::Error> {
    let claimed = sqlx::query(
        "UPDATE owner_turn_attempts SET state = 'pending', next_at = ?
          WHERE owner_turn = ? AND state = 'ambiguous'",
    )
    .bind(chrono::Utc::now().to_rfc3339())
    .bind(first_of(request_id))
    .execute(pool)
    .await?
    .rows_affected();
    Ok(claimed > 0)
}

/// Drops the resumes still to come in `session`: all of them for the owner (`all`), else those
/// of messages `principal` sent.
pub(super) async fn cancel(
    pool: &SqlitePool,
    session: &str,
    principal: &str,
    all: bool,
) -> Result<(), MessageError> {
    sqlx::query(
        "DELETE FROM owner_turn_attempts
          WHERE session_key = ?1 AND state = 'pending'
            AND (?2 OR owner_turn IN (
                 SELECT request_id FROM supervisor_messages WHERE session = ?1 AND sender = ?3))",
    )
    .bind(session)
    .bind(all)
    .bind(principal)
    .execute(pool)
    .await?;
    Ok(())
}

/// The wait before the next resume of a message whose `done` resumes all failed; `None` once the
/// ladder is spent.
pub(super) fn resume_delay(
    done: i64,
    failure: &str,
    now: chrono::DateTime<chrono::Utc>,
) -> Option<chrono::Duration> {
    let rung = chrono::Duration::minutes(*RESUME_LADDER_MINUTES.get(usize::try_from(done).ok()?)?);
    if !turn_outcome::is_usage_limit(failure) {
        return Some(rung);
    }
    Some(usage_reset_wait(failure, now).unwrap_or(if done == 0 {
        chrono::Duration::minutes(USAGE_LIMIT_FIRST_RESUME_MINUTES)
    } else {
        rung
    }))
}

/// How long until the usage limit an error names resets, when within [`USAGE_RESET_CAP_HOURS`];
/// never less than a minute.
fn usage_reset_wait(failure: &str, now: chrono::DateTime<chrono::Utc>) -> Option<chrono::Duration> {
    let text = failure
        .to_ascii_lowercase()
        .replace("retry after", "retry-after");
    let now_ms = now.timestamp_millis();
    let wait_ms =
        crate::supervisor::health::reset_at_from_text(&text, now_ms)?.checked_sub(now_ms)?;
    let wait = chrono::Duration::milliseconds(wait_ms);
    (wait > chrono::Duration::zero() && wait <= chrono::Duration::hours(USAGE_RESET_CAP_HOURS))
        .then(|| wait.max(chrono::Duration::minutes(1)))
}

/// What the failure reply adds for `rung`, in the owner's language.
pub(super) fn rung_words(rung: Rung) -> Option<String> {
    match rung {
        Rung::Queued { minutes, .. } => Some(crate::locale::text(
            &format!("{minutes}분 뒤에 다시 시도합니다."),
            &format!("It is tried again in {minutes} minutes."),
        )),
        Rung::Exhausted { attempts } => Some(crate::locale::text(
            &format!("{attempts}번 다시 시도해도 답하지 못해 그만둡니다. 다시 보내 주세요."),
            &format!("It could not be answered after {attempts} more tries, so the hub gave up. Please send it again."),
        )),
        Rung::None => None,
    }
}

/// The text of a resume of the message `first` that failed with `failure`, with what was steered
/// into its turns in order. Files travel inside the text, so they come along. A steer joins only a
/// turn of its own rank and never a quoted one ([`Messages::steer`]), so none gains authority here.
fn resume_text(first: &Row, steered: &[String], failure: &str) -> String {
    let error: String = failure.chars().take(120).collect();
    let mut text = format!(
        "{RESUME_MARKER} The hub could not answer the message below ({error}). Answer it now in this conversation, continuing any work already done. Message: {}",
        first.text
    );
    for added in steered {
        text.push_str("\n\nSent while it was being answered, apply it too: ");
        text.push_str(added);
    }
    text
}

impl Messages {
    /// Submits every resume whose time has come, each once: a message of the first message's
    /// sender, in its place, under the request id `<first>:resume:<n>`.
    pub(super) async fn release_resumes(&self) -> Result<(), MessageError> {
        let due: Vec<(String, String, i64, Option<String>)> = sqlx::query_as(
            "SELECT a.owner_turn, a.session_key, a.attempt, a.failure FROM owner_turn_attempts a
               JOIN supervisor_messages m ON m.request_id = a.owner_turn AND m.session = a.session_key
              WHERE a.state = 'pending' AND a.next_at IS NOT NULL AND a.next_at <= ?
              ORDER BY a.next_at",
        )
        .bind(chrono::Utc::now().to_rfc3339())
        .fetch_all(&self.pool)
        .await?;
        for (first_id, session, attempt, failure) in due {
            let failure = failure.unwrap_or_default();
            // One message that cannot be resumed never holds back the others.
            if let Err(error) = self.release(&first_id, &session, attempt, &failure).await {
                tracing::warn!(session, request = %first_id, %error, "a failed message was not resumed");
                if error.code != MESSAGE_STORE {
                    self.give_up(&first_id, &session, &error).await?;
                }
            }
        }
        Ok(())
    }

    async fn release(
        &self,
        first_id: &str,
        session: &str,
        attempt: i64,
        failure: &str,
    ) -> Result<(), MessageError> {
        let Some(first) = self.row(first_id).await? else {
            return Ok(());
        };
        let principal = match first.sender() {
            Sender::Owner(principal) | Sender::Person(principal) => principal,
            Sender::Webhook(_) | Sender::Internal(_) => return Ok(()),
        };
        let steered: Vec<String> = sqlx::query_scalar(
            "SELECT text FROM supervisor_messages
              WHERE session = ?1 AND sender_kind != 'internal'
                AND (joined = ?2 OR substr(joined, 1, length(?2) + length(?3)) = ?2 || ?3)
              ORDER BY seq",
        )
        .bind(session)
        .bind(first_id)
        .bind(RESUME_SUFFIX)
        .fetch_all(&self.pool)
        .await?;
        let submission = Submission {
            request_id: format!("{first_id}{RESUME_SUFFIX}{attempt}"),
            sender: SenderIn::Person(principal),
            origin: first.origin()?,
            text: resume_text(&first, &steered, failure),
            session: (first.sender_kind == "owner").then(|| session.to_owned()),
            cwd: None,
            title: None,
        };
        // The same id and text again (a stop between these two writes) is the stored message.
        if first.quoted {
            self.submit_quoted(submission).await?;
        } else {
            self.submit(submission).await?;
        }
        sqlx::query(
            "UPDATE owner_turn_attempts SET next_at = NULL
              WHERE session_key = ? AND owner_turn = ? AND attempt = ? AND state = 'pending'",
        )
        .bind(session)
        .bind(first_id)
        .bind(attempt)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Ends the ladder of a message that can never be resumed and tells its chat why.
    async fn give_up(
        &self,
        first_id: &str,
        session: &str,
        why: &MessageError,
    ) -> Result<(), MessageError> {
        let chat = match self.row(first_id).await? {
            Some(first) => match first.origin()?.reply {
                Reply::Messenger { session } => Some(session),
                _ => None,
            },
            None => None,
        };
        let mut tx = self.pool.begin().await?;
        sqlx::query(
            "UPDATE owner_turn_attempts SET state = 'exhausted', failure = ?, next_at = NULL
              WHERE session_key = ? AND owner_turn = ? AND state = 'pending'",
        )
        .bind(why.to_string())
        .bind(session)
        .bind(first_id)
        .execute(&mut *tx)
        .await?;
        let queued = match &chat {
            Some(chat) => {
                let notice = crate::locale::text(
                    &format!(
                        "이 메시지는 다시 시도할 수 없어 그만둡니다 ({why}). 다시 보내 주세요."
                    ),
                    &format!("This message cannot be tried again ({why}). Please send it again."),
                );
                crate::chat::reply::enqueue_reply(&mut *tx, chat, &notice)
                    .await
                    .map_err(|error| MessageError::new(MESSAGE_STORE, error.to_string()))?
                    .map(|id| (id, chat))
            }
            None => None,
        };
        tx.commit().await?;
        if let Some((id, chat)) = queued {
            crate::chat::reply::post_queued(&self.pool, id, chat).await;
        }
        Ok(())
    }
}
