//! A Discord voice utterance of the owner is a message of the supervisor's default session.
//!
//! It goes through the same route as a typed one ([`Messages`]) and what is spoken back is the
//! turn's result. Speech during a running turn is steered into it. Dropping the future stops
//! waiting and speaking only: the message is already stored and its turn runs on.

use std::collections::HashMap;
use std::sync::Arc;

use sqlx::SqlitePool;
use uuid::Uuid;

use crate::error::{HubError, Result};
use crate::running_bot::BotSlot;
use crate::supervisor::messages::{
    MessageError, Messages, Origin, Place, Reply, SenderIn, Submission,
};
use crate::supervisor::transcript::SPOKEN_PREFIX;
use crate::supervisor::spoken;

static CONTEXT: BotSlot<SqlitePool> = BotSlot::new();
/// Voice channel to the Discord user who had the bot join it: the owner, the only one whose
/// commands are taken.
static BOUND: BotSlot<HashMap<u64, u64>> = BotSlot::new();

/// The hub whose owner voice turns act for.
pub fn install(pool: SqlitePool) {
    CONTEXT.set(pool);
}

pub fn bind(voice_channel: u64, owner: u64) {
    BOUND.with(|bound| bound.insert(voice_channel, owner));
}

/// What to say to one transcript heard on `voice_channel`; `None` when there is nothing to say.
pub async fn respond_bound(
    voice_channel: u64,
    speaker: Option<u64>,
    transcript: &str,
) -> Result<Option<String>> {
    let (Some(pool), Some(messages)) = (CONTEXT.get(), crate::supervisor::messages::installed())
    else {
        return Err(HubError::message("no supervisor session is running"));
    };
    respond(&messages, &pool, voice_channel, speaker, transcript).await
}

pub async fn respond(
    messages: &Arc<Messages>,
    pool: &SqlitePool,
    voice_channel: u64,
    speaker: Option<u64>,
    transcript: &str,
) -> Result<Option<String>> {
    let owner = BOUND
        .with(|bound| bound.get(&voice_channel).copied())
        .ok_or_else(|| {
            HubError::message(format!("voice channel {voice_channel} has no owner bound"))
        })?;
    // Anyone else in the channel is heard by the microphone, not by the owner's session.
    if speaker != Some(owner) {
        tracing::debug!(?speaker, "speech of someone other than the owner is not taken");
        return Ok(None);
    }
    let principal = crate::chat::owner_turn::owner_principal(pool)
        .await
        .ok_or_else(|| HubError::message("this installation has no single supervisor owner"))?;
    let failed = |error: MessageError| HubError::message(error.to_string());
    let origin = Origin {
        surface: crate::chat::discord::PROVIDER,
        place: Place::Private,
        reply: Reply::App {
            client: "discord-voice".to_owned(),
        },
    };
    let results = messages.subscribe();
    let submission = Submission {
        request_id: format!("{SPOKEN_PREFIX}{}", Uuid::new_v4()),
        sender: SenderIn::Person(principal),
        origin: origin.clone(),
        text: transcript.to_owned(),
        session: None,
        cwd: None,
    };
    // Its own task: speech that interrupts this turn must not drop a half-stored message.
    let route = Arc::clone(messages);
    let accepted = tokio::spawn(async move { route.steer(submission).await })
        .await
        .map_err(|error| HubError::message(format!("the voice message was not taken: {error}")))?
        .map_err(failed)?;
    let settled = spoken::reply(messages, results, &accepted, &origin)
        .await
        .map_err(failed)?;
    Ok(settled
        .and_then(|message| message.reply)
        .filter(|said| !said.trim().is_empty() && !crate::chat::reply::is_explicit_silence(said)))
}
