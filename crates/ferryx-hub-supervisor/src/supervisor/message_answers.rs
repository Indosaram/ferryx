//! Which question a person's message to a pane session answers.
//!
//! The surface records what the message points at before it is submitted ([`note_reference`]):
//! the question its client named, or the post it replies to. When its turn opens, the pane route
//! reads it back as the question reference of the turn ([`turn_reference`]); the turn's work
//! tools then bind the answer by the rules of [`questions::bind`], so a short reply such as "1"
//! answers the quoted question, else the newest one shown, and only the owner's own reply does.
//! A question the retired core asked is answered at intake ([`take_answer`]), in the message
//! text, as before.
use sqlx::SqlitePool;

use super::admission::{ActorContext, AdmissionError};
use super::questions::{self, Reference};
use super::ChannelProvider;

/// Whose message it is and where in his chats: the conversation its questions are in.
#[derive(Clone, Copy)]
pub struct Place<'a> {
    pub owner: &'a str,
    pub adapter: ChannelProvider,
    pub conversation_id: &'a str,
    pub channel_id: &'a str,
    /// The thread the message is in (empty at the top level), in a chat that has threads.
    pub thread_id: Option<&'a str>,
}

impl Place<'_> {
    /// The conversation whose questions a message here answers.
    pub async fn conversation(
        &self,
        pool: &SqlitePool,
    ) -> Result<questions::Conversation, AdmissionError> {
        let Some(thread) = self.thread_id else {
            return Ok(questions::Conversation::channel(
                self.adapter,
                self.channel_id,
            ));
        };
        questions::Conversation::threaded(
            pool,
            self.owner,
            self.adapter,
            self.conversation_id.to_owned(),
            self.channel_id,
            thread,
        )
        .await
    }
}

/// What the message reads as when `actor`'s message answers a question the retired core asked in
/// `place`; `None` when it answers none. The core's open questions there are closed either way.
pub async fn take_answer(
    pool: &SqlitePool,
    place: &Place<'_>,
    actor: &ActorContext,
    reference: Option<&Reference>,
    unnamed: bool,
) -> Option<String> {
    let conversation = match place.conversation(pool).await {
        Ok(conversation) => conversation,
        Err(error) => {
            tracing::warn!(%error, "the questions of an owner chat were not read");
            return None;
        }
    };
    let answer = core_answer(pool, actor, &conversation, reference, unnamed).await;
    close_core_questions(pool, actor, &conversation).await;
    answer
}

/// Records that `actor`'s stored message in `place` answers the open question it is bound to
/// ([`questions::note_answer`]), so that a failed turn of it shows him that question again.
pub async fn note_answered(
    pool: &SqlitePool,
    place: &Place<'_>,
    actor: &ActorContext,
    reference: Option<&Reference>,
) {
    let conversation = match place.conversation(pool).await {
        Ok(conversation) => conversation,
        Err(error) => {
            tracing::warn!(%error, "the questions of an owner chat were not read");
            return;
        }
    };
    if let Err(error) = questions::note_answer(pool, actor, &conversation, reference).await {
        tracing::warn!(%error, "the question an owner message answers was not recorded");
    }
}

async fn core_answer(
    pool: &SqlitePool,
    actor: &ActorContext,
    conversation: &questions::Conversation,
    reference: Option<&Reference>,
    unnamed: bool,
) -> Option<String> {
    let (asked, picked) = questions::answer_core(pool, actor, conversation, reference, unnamed)
        .await
        .map_err(|error| tracing::warn!(%error, "a core question was not answered"))
        .ok()??;
    Some(format!(
        "The owner's answer to your question \"{asked}\": {picked}"
    ))
}

/// Closes the core's open questions in `conversation`: the next message of the owner who was
/// asked answers them, whatever it says.
async fn close_core_questions(
    pool: &SqlitePool,
    actor: &ActorContext,
    conversation: &questions::Conversation,
) {
    if let Err(error) = sqlx::query(
        "UPDATE supervisor_questions SET status = 'answered', answered_at = ?, answered_by = ?
         WHERE missing = ? AND owner_principal = ? AND status = 'open'
           AND adapter = ? AND channel_id = ? AND thread_id = ?",
    )
    .bind(chrono::Utc::now().to_rfc3339())
    .bind(questions::source_of(actor))
    .bind(questions::CORE_QUESTION)
    .bind(&actor.principal)
    .bind(conversation.adapter().as_str())
    .bind(conversation.channel_id())
    .bind(conversation.thread_id())
    .execute(pool)
    .await
    {
        tracing::warn!(%error, "an answered core question was not closed");
    }
}

/// Records what the message `request_id` points at. The first record of a message stays: a
/// repeated delivery is the same message.
pub async fn note_reference(
    pool: &SqlitePool,
    request_id: &str,
    reference: &Reference,
) -> sqlx::Result<()> {
    let (question, message) = match reference {
        Reference::Question(question) => (Some(question), None),
        Reference::Message(message) => (None, Some(message)),
    };
    sqlx::query(
        "INSERT INTO supervisor_message_references(request_id, question_id, message_id)
         VALUES (?, ?, ?) ON CONFLICT(request_id) DO NOTHING",
    )
    .bind(request_id)
    .bind(question)
    .bind(message)
    .execute(pool)
    .await?;
    Ok(())
}

/// The question reference of the turn of the message `request_id` from `adapter`: the question
/// its client named, or the newest of `owner`'s questions the post it replies to showed. A reply
/// to a post that showed none of his questions points at nothing.
pub async fn turn_reference(
    pool: &SqlitePool,
    adapter: ChannelProvider,
    owner: &str,
    request_id: &str,
) -> sqlx::Result<Option<Reference>> {
    let stored: Option<(Option<String>, Option<String>)> = sqlx::query_as(
        "SELECT question_id, message_id FROM supervisor_message_references WHERE request_id = ?",
    )
    .bind(request_id)
    .fetch_optional(pool)
    .await?;
    let message = match stored {
        None => return Ok(None),
        Some((Some(question), _)) => return Ok(Some(Reference::Question(question))),
        Some((None, None)) => return Ok(None),
        Some((None, Some(message))) => message,
    };
    let shown: Option<String> = sqlx::query_scalar(
        "SELECT q.question_id
           FROM chat_posts post, json_each(post.asks_json) asked
           JOIN supervisor_questions q ON q.question_id = asked.value
          WHERE post.platform = ? AND post.message_id = ? AND q.owner_principal = ?
          ORDER BY q.status = 'open' DESC, q.rowid DESC LIMIT 1",
    )
    .bind(adapter.as_str())
    .bind(&message)
    .bind(owner)
    .fetch_optional(pool)
    .await?;
    Ok(shown.map(Reference::Question))
}

#[cfg(test)]
#[path = "message_answers/tests.rs"]
mod tests;
