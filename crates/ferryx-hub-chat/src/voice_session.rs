//! A Discord voice utterance of the owner is a message of the supervisor.
//!
//! It goes through the same route as a typed one ([`Messages`]) and what is spoken back is the
//! turn's result. Speech during a running turn is steered into it. Dropping the future stops
//! waiting and speaking only: the message is already stored and its turn runs on.
//!
//! A voice channel is in a server, so other people can hear the answer. While anyone but the
//! owner (and the bot) is in it, the utterance goes to that voice channel's own session, which
//! holds none of the owner's private conversation; with the owner alone it goes to his default
//! session.

use std::collections::HashMap;
use std::sync::Arc;

use sqlx::SqlitePool;
use uuid::Uuid;

use crate::error::{HubError, Result};
use crate::running_bot::BotSlot;
use crate::supervisor::messages::{
    MessageError, Messages, Origin, Place, Reply, SenderIn, Submission,
};
use crate::supervisor::spoken;
use crate::supervisor::transcript::SPOKEN_PREFIX;

static CONTEXT: BotSlot<SqlitePool> = BotSlot::new();
/// Voice channel to the server it is in and the Discord user who had the bot join it: the owner,
/// the only one whose speech is taken.
static BOUND: BotSlot<HashMap<u64, Bound>> = BotSlot::new();

#[derive(Debug, Clone, Copy)]
struct Bound {
    guild: u64,
    owner: u64,
}

/// The hub whose owner voice turns act for.
pub fn install(pool: SqlitePool) {
    CONTEXT.set(pool);
}

pub fn bind(guild: u64, voice_channel: u64, owner: u64) {
    BOUND.with(|bound| bound.insert(voice_channel, Bound { guild, owner }));
}

/// Who hears an answer spoken in a voice channel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Listeners {
    /// The owner alone (and the bot).
    Owner,
    /// Someone else is in the channel too.
    Shared,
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
    let bound = bound(voice_channel)?;
    // Read for every utterance: people come and go while the bot stays.
    let listeners = if crate::discord_voice::others_in(bound.guild, voice_channel, bound.owner) {
        Listeners::Shared
    } else {
        Listeners::Owner
    };
    respond(&messages, &pool, voice_channel, speaker, transcript, listeners).await
}

fn bound(voice_channel: u64) -> Result<Bound> {
    BOUND
        .with(|bound| bound.get(&voice_channel).copied())
        .ok_or_else(|| HubError::message(format!("voice channel {voice_channel} has no owner bound")))
}

pub async fn respond(
    messages: &Arc<Messages>,
    pool: &SqlitePool,
    voice_channel: u64,
    speaker: Option<u64>,
    transcript: &str,
    listeners: Listeners,
) -> Result<Option<String>> {
    let Bound { guild, owner } = bound(voice_channel)?;
    // Anyone else in the channel is heard by the microphone, not taken as an order.
    if speaker != Some(owner) {
        tracing::debug!(?speaker, "speech of someone other than the owner is not taken");
        return Ok(None);
    }
    let principal = crate::chat::owner_turn::owner_principal(pool)
        .await
        .ok_or_else(|| HubError::message("this installation has no single supervisor owner"))?;
    let failed = |error: MessageError| HubError::message(error.to_string());
    let place = match listeners {
        Listeners::Owner => Place::Private,
        Listeners::Shared => Place::Channel {
            address: crate::chat::intake::channel_address(
                crate::chat::discord::PLATFORM,
                Some(&guild.to_string()),
                &voice_channel.to_string(),
            ),
        },
    };
    let origin = Origin {
        surface: crate::chat::discord::PROVIDER,
        place,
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
    let accepted = crate::running_bot::spawn(async move { route.steer(submission).await })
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::supervisor::pane_session::DEFAULT_SESSION;

    async fn owner_pool() -> SqlitePool {
        let pool = crate::storage::memory().await.unwrap();
        crate::supervisor::ensure_identity(&pool, "discord:OWNER").await.unwrap();
        pool
    }

    /// The owner alone in the voice channel talks to his default session; with a colleague in
    /// the room the same words go to the voice channel's own session, never the private one.
    #[tokio::test]
    async fn a_voice_channel_with_someone_else_in_it_uses_its_own_session() {
        let pool = owner_pool().await;
        let scripted = crate::supervisor::scripted_pane::route(&pool).await;
        bind(900, 77, 5);
        let alone = respond(&scripted.route, &pool, 77, Some(5), "status?", Listeners::Owner)
            .await
            .unwrap();
        assert!(alone.is_some_and(|said| said.starts_with("answer: ")));
        let shared = respond(&scripted.route, &pool, 77, Some(5), "status?", Listeners::Shared)
            .await
            .unwrap();
        assert!(shared.is_some_and(|said| said.starts_with("answer: ")));
        let sessions: Vec<String> = sqlx::query_scalar(
            "SELECT session FROM supervisor_messages ORDER BY seq",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        let room = crate::chat::intake::channel_address(crate::chat::discord::PLATFORM, Some("900"), "77");
        assert_eq!(sessions, vec![DEFAULT_SESSION.to_owned(), room]);
        // Someone else speaking is never taken, alone or not.
        let other = respond(&scripted.route, &pool, 77, Some(6), "delete it", Listeners::Shared)
            .await
            .unwrap();
        assert_eq!(other, None);
    }
}
