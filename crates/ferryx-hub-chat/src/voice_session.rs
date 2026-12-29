//! A Discord voice utterance of the owner is a message of the supervisor.
//!
//! It goes through the same route as a typed one ([`Messages`]) and what is spoken back is the
//! turn's result. Speech during a running turn is steered into it. Dropping the future stops
//! waiting and speaking only: the message is already stored and its turn runs on.
//!
//! A voice channel is in a server, so other people can hear the answer. While anyone but the
//! owner (and the bot) is in it, the utterance goes to that voice channel's own session, which
//! holds none of the owner's private conversation; with the owner alone it goes to his default
//! session. An answer can take minutes: if someone joined meanwhile, an answer of the default
//! session is not read out; the room hears only that it is in the owner's supervisor chat, where
//! the message route stored it.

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

/// An answer to speak, and whether it came from the owner's private session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Spoken {
    pub text: String,
    pub private: bool,
}

/// Said instead of a private answer when someone else is in the room.
pub fn answer_kept_private() -> String {
    crate::locale::text(
        "다른 사람이 있어서 답은 읽지 않았어요. 수퍼바이저 채팅에 있어요.",
        "Someone else is here, so the answer is not read out. It is in your supervisor chat.",
    )
}

/// Who is in `voice_channel` now; an unbound channel counts as shared.
pub fn listeners_now(voice_channel: u64) -> Listeners {
    match bound(voice_channel) {
        Ok(bound) if !crate::discord_voice::others_in(bound.guild, voice_channel, bound.owner) => {
            Listeners::Owner
        }
        _ => Listeners::Shared,
    }
}

/// What may be spoken of `spoken` in `voice_channel` now.
pub fn sayable(voice_channel: u64, spoken: &Spoken) -> String {
    sayable_to(spoken, listeners_now(voice_channel))
}

fn sayable_to(spoken: &Spoken, listeners: Listeners) -> String {
    if spoken.private && listeners == Listeners::Shared {
        answer_kept_private()
    } else {
        spoken.text.clone()
    }
}

/// What to say to one transcript heard on `voice_channel`; `None` when there is nothing to say.
pub async fn respond_bound(
    voice_channel: u64,
    speaker: Option<u64>,
    transcript: &str,
) -> Result<Option<Spoken>> {
    let (Some(pool), Some(messages)) = (CONTEXT.get(), crate::supervisor::messages::installed())
    else {
        return Err(HubError::message("no supervisor session is running"));
    };
    bound(voice_channel)?;
    // Read for every utterance: people come and go while the bot stays.
    let listeners = listeners_now(voice_channel);
    respond(
        &messages,
        &pool,
        voice_channel,
        speaker,
        transcript,
        listeners,
    )
    .await
}

fn bound(voice_channel: u64) -> Result<Bound> {
    BOUND
        .with(|bound| bound.get(&voice_channel).copied())
        .ok_or_else(|| {
            HubError::message(format!("voice channel {voice_channel} has no owner bound"))
        })
}

pub async fn respond(
    messages: &Arc<Messages>,
    pool: &SqlitePool,
    voice_channel: u64,
    speaker: Option<u64>,
    transcript: &str,
    listeners: Listeners,
) -> Result<Option<Spoken>> {
    let Bound { guild, owner } = bound(voice_channel)?;
    // Anyone else in the channel is heard by the microphone, not taken as an order.
    if speaker != Some(owner) {
        tracing::debug!(
            ?speaker,
            "speech of someone other than the owner is not taken"
        );
        return Ok(None);
    }
    let principal = crate::chat::owner_turn::owner_principal(pool)
        .await
        .ok_or_else(|| HubError::message("this installation has no single supervisor owner"))?;
    let failed = |error: MessageError| HubError::message(error.to_string());
    let submission = submission(principal, guild, voice_channel, transcript, listeners);
    let origin = submission.origin.clone();
    let results = messages.subscribe();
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
        .filter(|said| !said.trim().is_empty() && !crate::chat::reply::is_explicit_silence(said))
        .map(|text| Spoken {
            text,
            private: listeners == Listeners::Owner,
        }))
}

/// The owner's utterance as a message: of his default session while he is alone, of the voice
/// channel's own session while anyone else may hear the answer.
fn submission(
    principal: String,
    guild: u64,
    voice_channel: u64,
    transcript: &str,
    listeners: Listeners,
) -> Submission {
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
    Submission {
        request_id: format!("{SPOKEN_PREFIX}{}", Uuid::new_v4()),
        sender: SenderIn::Person(principal),
        origin: Origin {
            surface: crate::chat::discord::PROVIDER,
            place,
            reply: Reply::App {
                client: "discord-voice".to_owned(),
            },
        },
        text: transcript.to_owned(),
        session: None,
        cwd: None,
        title: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::supervisor::pane_session::DEFAULT_SESSION;

    async fn owner_pool() -> SqlitePool {
        let pool = crate::storage::memory().await.unwrap();
        crate::supervisor::ensure_identity(&pool, "discord:OWNER")
            .await
            .unwrap();
        pool
    }

    /// The owner alone in the voice channel talks to his default session; with a colleague in
    /// the room the same words go to the voice channel's own session, never the private one.
    #[tokio::test]
    async fn a_voice_channel_with_someone_else_in_it_uses_its_own_session() {
        let pool = owner_pool().await;
        let scripted = crate::supervisor::scripted_pane::route(&pool).await;
        let owner = crate::chat::owner_turn::owner_principal(&pool)
            .await
            .unwrap();
        let alone = scripted
            .route
            .submit(submission(
                owner.clone(),
                900,
                77,
                "status?",
                Listeners::Owner,
            ))
            .await
            .unwrap();
        assert_eq!(alone.session, DEFAULT_SESSION);
        let shared = scripted
            .route
            .submit(submission(owner, 900, 77, "status?", Listeners::Shared))
            .await
            .unwrap();
        let room =
            crate::chat::intake::channel_address(crate::chat::discord::PLATFORM, Some("900"), "77");
        let address: Option<String> =
            sqlx::query_scalar("SELECT address FROM supervisor_pane_sessions WHERE session = ?")
                .bind(&shared.session)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_ne!(
            shared.session, DEFAULT_SESSION,
            "never the owner's private session"
        );
        assert_eq!(address.as_deref(), Some(room.as_str()));
    }

    /// Someone else speaking in the room is never taken, alone or not.
    #[tokio::test]
    async fn only_the_owner_s_speech_is_taken() {
        let pool = owner_pool().await;
        let scripted = crate::supervisor::scripted_pane::route(&pool).await;
        bind(901, 78, 5);
        let other = respond(
            &scripted.route,
            &pool,
            78,
            Some(6),
            "delete it",
            Listeners::Shared,
        )
        .await
        .unwrap();
        assert_eq!(other, None);
        let stored: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM supervisor_messages")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(stored, 0);
    }

    /// Someone who joined while the answer was on its way never hears the owner's private one;
    /// an answer of the room's own session is read out whoever is there.
    #[test]
    fn a_private_answer_is_not_read_out_to_someone_who_joined() {
        let private = Spoken {
            text: "your schedule".into(),
            private: true,
        };
        assert_eq!(sayable_to(&private, Listeners::Owner), "your schedule");
        assert_eq!(
            sayable_to(&private, Listeners::Shared),
            answer_kept_private()
        );
        let room = Spoken {
            text: "build is green".into(),
            private: false,
        };
        assert_eq!(sayable_to(&room, Listeners::Shared), "build is green");
    }

    /// The room is read again when the answer is spoken: a channel nobody bound, or one whose
    /// voice states are not known, is shared.
    #[test]
    fn the_room_is_read_again_before_speaking() {
        let spoken = Spoken {
            text: "your schedule".into(),
            private: true,
        };
        assert_eq!(
            sayable(4501, &spoken),
            answer_kept_private(),
            "unbound channel"
        );
        bind(4502, 4503, 5);
        assert_eq!(
            sayable(4503, &spoken),
            answer_kept_private(),
            "no voice states known"
        );
    }
}
