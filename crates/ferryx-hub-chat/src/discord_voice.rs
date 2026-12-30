//! Join a Discord voice channel with Songbird, group decoded PCM, and speak the reply.
//! Opus is decoded by Songbird (`Decode`, 16 kHz, mono), the same receive format omo uses.
use std::collections::HashMap;
#[cfg(feature = "hub-voice")]
use std::num::NonZeroU64;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex, OnceLock};
#[cfg(any(feature = "hub-voice", test))]
use std::time::Duration;

#[cfg(feature = "hub-voice")]
use async_trait::async_trait;
use serde_json::Value;
use tokio::sync::{broadcast, mpsc, watch, Mutex};

use crate::discord_surface::{
    interaction_guild, voice_gateway_update, voice_state_payload, voice_subcommand,
    VoiceGatewayUpdate,
};
#[cfg(feature = "hub-voice")]
use crate::discord_surface::{interaction_user, voice_channel_option};
use crate::running_bot::BotSlot;
use crate::voice::VoiceSettings;
#[cfg(feature = "hub-voice")]
use crate::voice::{
    format_voice_transcript, pcm_bytes_to_samples, pcm_to_wav, spoken_text, OPENAI_PCM_CHANNELS,
    OPENAI_PCM_RATE,
};
#[cfg(feature = "hub-voice")]
use crate::voice_pcm::{Utterance, UtteranceAssembler, VoicePacket};

#[cfg(feature = "hub-voice")]
const RECEIVE_SAMPLE_RATE: u32 = 16_000;
#[cfg(feature = "hub-voice")]
const RECEIVE_CHANNELS: u16 = 1;

struct LiveCall {
    stop: watch::Sender<bool>,
    generation: Arc<AtomicU64>,
    driver: Arc<Mutex<songbird::Driver>>,
}

fn outbound() -> &'static StdMutex<Option<mpsc::Sender<String>>> {
    static SLOT: OnceLock<StdMutex<Option<mpsc::Sender<String>>>> = OnceLock::new();
    SLOT.get_or_init(|| StdMutex::new(None))
}

fn notices() -> &'static broadcast::Sender<VoiceGatewayUpdate> {
    static TX: OnceLock<broadcast::Sender<VoiceGatewayUpdate>> = OnceLock::new();
    TX.get_or_init(|| broadcast::channel(64).0)
}

/// The voice channel of each user, by guild.
static STATES: BotSlot<HashMap<u64, HashMap<u64, u64>>> = BotSlot::new();
static CALLS: BotSlot<HashMap<u64, LiveCall>> = BotSlot::new();
static BOT_USER: BotSlot<u64> = BotSlot::new();

pub struct GatewayAttachment;

impl Drop for GatewayAttachment {
    fn drop(&mut self) {
        if let Ok(mut slot) = outbound().lock() {
            *slot = None;
        }
    }
}

/// How long [`end_calls`] waits for one call's driver.
const LEAVE_WAIT: std::time::Duration = std::time::Duration::from_secs(2);

/// Ends every live voice call: its hub is closing, and no later bot speaks in it. Boxed, so the
/// callers' futures do not carry the voice driver's types.
pub fn end_calls() -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> {
    let calls = CALLS.with(std::mem::take);
    Box::pin(async move {
        for call in calls.into_values() {
            let _ = call.stop.send(true);
            call.generation.fetch_add(1, Ordering::AcqRel);
            // A driver stuck in its own work ends when its last user drops it; the switch that
            // closes this hub does not wait for that.
            let leave = async { call.driver.lock().await.leave() };
            if tokio::time::timeout(LEAVE_WAIT, leave).await.is_err() {
                tracing::warn!("a voice call did not leave with its hub in time");
            }
        }
    })
}

pub fn attach(sender: mpsc::Sender<String>) -> GatewayAttachment {
    if let Ok(mut slot) = outbound().lock() {
        *slot = Some(sender);
    }
    GatewayAttachment
}

pub fn observe(frame: &Value) {
    let Some(update) = voice_gateway_update(frame) else {
        return;
    };
    match &update {
        VoiceGatewayUpdate::Ready { user_id } => {
            BOT_USER.set(*user_id);
        }
        VoiceGatewayUpdate::State {
            guild_id,
            user_id,
            channel_id,
            ..
        } => {
            STATES.with(|states| {
                let guild = states.entry(*guild_id).or_default();
                match channel_id {
                    Some(channel) => guild.insert(*user_id, *channel),
                    None => guild.remove(user_id),
                }
            });
        }
        VoiceGatewayUpdate::Server { .. } => {}
    }
    let _ = notices().send(update);
}

/// Whether anyone but `owner` and the bot may be in `voice_channel` of `guild` now, as the
/// gateway's voice states last said. States that do not show the owner in that channel (none
/// read yet, or lost with a gateway reconnect) are not known, and unknown counts as others.
pub fn others_in(guild: u64, voice_channel: u64, owner: u64) -> bool {
    let bot = BOT_USER.get();
    STATES.with(|states| {
        let Some(users) = states.get(&guild) else {
            return true;
        };
        users.get(&owner) != Some(&voice_channel)
            || users.iter().any(|(user, channel)| {
                *channel == voice_channel && *user != owner && Some(*user) != bot
            })
    })
}

pub async fn answer(data: &Value) -> Result<String, String> {
    let settings = VoiceSettings::from_lookup(&|name| crate::hub_env::var(name).ok());
    match voice_subcommand(data).unwrap_or("") {
        "leave" => leave(&settings, interaction_guild(data)).await,
        "join" => join(&settings, data).await,
        _ => Err("Usage: /voice join or /voice leave.".into()),
    }
}

async fn join(settings: &VoiceSettings, data: &Value) -> Result<String, String> {
    if let Some(reason) = settings.unavailable_reason() {
        return Err(reason.to_owned());
    }
    #[cfg(not(feature = "hub-voice"))]
    {
        let _ = data;
        Err("Discord voice playback is compiled with hub-voice.".into())
    }
    #[cfg(feature = "hub-voice")]
    {
        if !crate::chat::discord::voice_receive_from_env() {
            return Err(
                "Discord voice needs DISCORD_VOICE_RECEIVE=on so the gateway requests GUILD_VOICE_STATES."
                    .into(),
            );
        }
        let guild_id = interaction_guild(data)
            .ok_or_else(|| "Voice channels are only available in a server.".to_owned())?;
        let user_id = interaction_user(data).unwrap_or(0);
        let voice_channel = match voice_channel_option(data) {
            Some(channel) => channel,
            None => STATES
                .with(|states| states.get(&guild_id)?.get(&user_id).copied())
                .ok_or_else(|| {
                    "Join a voice channel first, or pass one to `/voice join`.".to_owned()
                })?,
        };
        let _ = nonzero(guild_id)?;
        let _ = nonzero(voice_channel)?;
        let bot = BOT_USER
            .get()
            .ok_or("Discord gateway has not identified yet.")?;
        let (generation, epoch) = retire(guild_id).await;
        let mut notices = notices().subscribe();
        send_state(guild_id, Some(voice_channel)).await?;
        let (session_id, endpoint, token) =
            collect_voice_connection(&mut notices, guild_id, bot, Duration::from_secs(15)).await?;
        let info = songbird::ConnectionInfo {
            channel_id: Some(songbird::id::ChannelId(nonzero(voice_channel)?)),
            endpoint,
            guild_id: songbird::id::GuildId(nonzero(guild_id)?),
            session_id,
            token,
            user_id: songbird::id::UserId(nonzero(bot)?),
        };
        let mut driver = songbird::Driver::new(driver_config());
        driver.mute(false);
        let (packet_tx, packet_rx) = mpsc::channel(256);
        let listener = SongbirdAudioEventListener {
            sender: packet_tx,
            generation: generation.clone(),
            epoch,
        };
        driver.add_global_event(
            songbird::Event::Core(songbird::CoreEvent::VoiceTick),
            listener.clone(),
        );
        driver.add_global_event(
            songbird::Event::Core(songbird::CoreEvent::SpeakingStateUpdate),
            listener.clone(),
        );
        driver.add_global_event(
            songbird::Event::Core(songbird::CoreEvent::ClientDisconnect),
            listener,
        );
        if let Err(error) = driver.connect(info).await {
            let _ = send_state(guild_id, None).await;
            return Err(format!("Could not join the voice channel: {error}"));
        }
        let (stop_tx, stop_rx) = watch::channel(false);
        let driver = Arc::new(Mutex::new(driver));
        let call = LiveCall {
            stop: stop_tx,
            generation: generation.clone(),
            driver: driver.clone(),
        };
        CALLS.with(|calls| calls.insert(guild_id, call));
        let silence = settings.silence();
        let min_speech = settings.min_speech();
        let max_speech = settings.max_speech();
        crate::voice_session::bind(guild_id, voice_channel, user_id);
        let owned = settings.clone();
        crate::running_bot::spawn(listen(
            packet_rx,
            driver,
            owned,
            voice_channel,
            bot,
            stop_rx,
            generation,
            epoch,
            silence,
            min_speech,
            max_speech,
        ));
        Ok(format!(
            "Joined <#{voice_channel}>. I answer your speech out loud there."
        ))
    }
}

async fn leave(settings: &VoiceSettings, guild_id: Option<u64>) -> Result<String, String> {
    if let Some(reason) = settings.unavailable_reason() {
        return Err(reason.to_owned());
    }
    let Some(guild_id) = guild_id else {
        return Err("Voice channels are only available in a server.".into());
    };
    let previous = CALLS.with(|calls| calls.remove(&guild_id));
    let Some(previous) = previous else {
        return Ok("I am not in a voice channel in this server.".into());
    };
    let _ = previous.stop.send(true);
    previous.generation.fetch_add(1, Ordering::AcqRel);
    previous.driver.lock().await.leave();
    send_state(guild_id, None).await?;
    Ok("Left the voice channel.".into())
}

#[cfg(feature = "hub-voice")]
async fn retire(guild_id: u64) -> (Arc<AtomicU64>, u64) {
    let previous = CALLS.with(|calls| calls.remove(&guild_id));
    if let Some(previous) = previous {
        let _ = previous.stop.send(true);
        let epoch = previous.generation.fetch_add(1, Ordering::AcqRel) + 1;
        previous.driver.lock().await.leave();
        (previous.generation, epoch)
    } else {
        (Arc::new(AtomicU64::new(1)), 1)
    }
}

async fn send_state(guild_id: u64, channel_id: Option<u64>) -> Result<(), String> {
    let sender = outbound()
        .lock()
        .ok()
        .and_then(|slot| slot.clone())
        .ok_or_else(|| "Discord gateway is not connected.".to_owned())?;
    sender
        .send(voice_state_payload(guild_id, channel_id).to_string())
        .await
        .map_err(|_| "Discord gateway is not connected.".to_owned())
}

#[cfg(any(feature = "hub-voice", test))]
async fn collect_voice_connection(
    notices: &mut broadcast::Receiver<VoiceGatewayUpdate>,
    guild_id: u64,
    bot_user_id: u64,
    wait: Duration,
) -> Result<(String, String, String), String> {
    let deadline = tokio::time::Instant::now() + wait;
    let mut session_id: Option<String> = None;
    let mut endpoint: Option<String> = None;
    let mut token: Option<String> = None;
    loop {
        if let (Some(session_id), Some(endpoint), Some(token)) = (&session_id, &endpoint, &token) {
            return Ok((session_id.clone(), endpoint.clone(), token.clone()));
        }
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return Err("Timed out waiting for the Discord voice server.".into());
        }
        let update = match tokio::time::timeout(remaining, notices.recv()).await {
            Ok(Ok(update)) => update,
            Ok(Err(broadcast::error::RecvError::Lagged(_))) => continue,
            _ => return Err("Timed out waiting for the Discord voice server.".into()),
        };
        match update {
            VoiceGatewayUpdate::State {
                guild_id: guild,
                user_id,
                session_id: session,
                channel_id,
            } if guild == guild_id && user_id == bot_user_id && channel_id.is_some() => {
                if !session.is_empty() {
                    session_id = Some(session);
                }
            }
            VoiceGatewayUpdate::Server {
                guild_id: guild,
                endpoint: next_endpoint,
                token: next_token,
            } if guild == guild_id => {
                endpoint = Some(next_endpoint);
                token = Some(next_token);
            }
            _ => {}
        }
    }
}

#[cfg(feature = "hub-voice")]
fn driver_config() -> songbird::Config {
    songbird::Config::default()
        .decode_mode(songbird::driver::DecodeMode::Decode)
        .decode_channels(songbird::driver::Channels::Mono)
        .decode_sample_rate(songbird::driver::SampleRate::Hz16000)
}

#[cfg(feature = "hub-voice")]
fn nonzero(id: u64) -> Result<NonZeroU64, String> {
    NonZeroU64::new(id).ok_or_else(|| "Discord ids must be non-zero.".to_owned())
}

#[cfg(feature = "hub-voice")]
#[derive(Clone)]
struct SongbirdAudioEventListener {
    sender: mpsc::Sender<VoicePacket>,
    generation: Arc<AtomicU64>,
    epoch: u64,
}

#[cfg(feature = "hub-voice")]
impl SongbirdAudioEventListener {
    fn current(&self) -> bool {
        self.generation.load(Ordering::Acquire) == self.epoch
    }

    fn forward(&self, packet: VoicePacket) -> Option<songbird::Event> {
        match self.sender.try_send(packet) {
            Ok(()) | Err(mpsc::error::TrySendError::Full(_)) => None,
            Err(mpsc::error::TrySendError::Closed(_)) => Some(songbird::Event::Cancel),
        }
    }
}

#[cfg(feature = "hub-voice")]
#[async_trait]
impl songbird::EventHandler for SongbirdAudioEventListener {
    async fn act(&self, context: &songbird::EventContext<'_>) -> Option<songbird::Event> {
        if !self.current() {
            return Some(songbird::Event::Cancel);
        }
        match context {
            songbird::EventContext::VoiceTick(tick) => {
                for (ssrc, voice) in &tick.speaking {
                    if let Some(samples) = &voice.decoded_voice {
                        if let Some(cancel) = self.forward(VoicePacket::Pcm {
                            ssrc: *ssrc,
                            samples: samples.clone(),
                        }) {
                            return Some(cancel);
                        }
                    }
                }
                for ssrc in &tick.silent {
                    if let Some(cancel) = self.forward(VoicePacket::Silent { ssrc: *ssrc }) {
                        return Some(cancel);
                    }
                }
            }
            songbird::EventContext::SpeakingStateUpdate(update) => {
                if let Some(user_id) = update.user_id {
                    return self.forward(VoicePacket::Speaker {
                        ssrc: update.ssrc,
                        user_id: user_id.0,
                    });
                }
            }
            songbird::EventContext::ClientDisconnect(update) => {
                return self.forward(VoicePacket::Left {
                    user_id: update.user_id.0,
                });
            }
            _ => {}
        }
        None
    }
}

#[cfg(feature = "hub-voice")]
#[allow(clippy::too_many_arguments)]
async fn listen(
    mut receiver: mpsc::Receiver<VoicePacket>,
    driver: Arc<Mutex<songbird::Driver>>,
    settings: VoiceSettings,
    voice_channel_id: u64,
    bot_user_id: u64,
    mut stop: watch::Receiver<bool>,
    generation: Arc<AtomicU64>,
    epoch: u64,
    silence: Duration,
    min_speech: Duration,
    max_speech: Duration,
) {
    let mut assembler = UtteranceAssembler::new(
        RECEIVE_SAMPLE_RATE,
        RECEIVE_CHANNELS,
        silence,
        min_speech,
        max_speech,
    );
    let turn = Arc::new(AtomicU64::new(0));
    let mut worker: Option<tokio::task::JoinHandle<()>> = None;
    loop {
        let packet = tokio::select! {
            changed = stop.changed() => {
                if changed.is_err() || *stop.borrow() {
                    break;
                }
                continue;
            }
            packet = receiver.recv() => match packet {
                Some(packet) => packet,
                None => break,
            },
        };
        if generation.load(Ordering::Acquire) != epoch {
            break;
        }
        let speaking = matches!(packet, VoicePacket::Pcm { .. });
        if speaking {
            if let Some(handle) = worker.take() {
                turn.fetch_add(1, Ordering::AcqRel);
                handle.abort();
                driver.lock().await.stop();
            }
        }
        let Some(utterance) = assembler.push(packet) else {
            continue;
        };
        if utterance.user_id == Some(bot_user_id) {
            continue;
        }
        if let Some(handle) = worker.take() {
            handle.abort();
            driver.lock().await.stop();
        }
        let mine = turn.fetch_add(1, Ordering::AcqRel) + 1;
        let settings = settings.clone();
        let driver = driver.clone();
        let turn = turn.clone();
        let generation = generation.clone();
        worker = Some(crate::running_bot::spawn(speak_turn(
            driver,
            settings,
            utterance,
            voice_channel_id,
            generation,
            epoch,
            turn,
            mine,
        )));
    }
    if let Some(handle) = worker.take() {
        handle.abort();
    }
    driver.lock().await.stop();
}

#[cfg(feature = "hub-voice")]
#[allow(clippy::too_many_arguments)]
async fn speak_turn(
    driver: Arc<Mutex<songbird::Driver>>,
    settings: VoiceSettings,
    utterance: Utterance,
    voice_channel_id: u64,
    generation: Arc<AtomicU64>,
    epoch: u64,
    turn: Arc<AtomicU64>,
    mine: u64,
) {
    if generation.load(Ordering::Acquire) != epoch || turn.load(Ordering::Acquire) != mine {
        return;
    }
    let (Some(stt), Some(tts)) = (settings.stt().cloned(), settings.tts().cloned()) else {
        return;
    };
    let wav = match pcm_to_wav(
        utterance.sample_rate,
        utterance.channels,
        &utterance.samples,
    ) {
        Ok(wav) => wav,
        Err(error) => {
            tracing::warn!(%error, "voice wav failed");
            return;
        }
    };
    let raw = match crate::voice::transcribe(&stt, &wav).await {
        Ok(text) => text,
        Err(error) => {
            tracing::warn!(%error, "voice transcription failed");
            return;
        }
    };
    let transcript = format_voice_transcript(utterance.speaker_label().as_deref(), &raw);
    if transcript.is_empty()
        || generation.load(Ordering::Acquire) != epoch
        || turn.load(Ordering::Acquire) != mine
    {
        return;
    }
    let spoken =
        match crate::voice_session::respond_bound(voice_channel_id, utterance.user_id, &transcript)
            .await
        {
            // Nothing to say: not the owner, an empty reply, or one an earlier utterance speaks.
            Ok(None) => return,
            Ok(Some(spoken)) => spoken,
            Err(error) => {
                tracing::warn!(%error, "voice turn failed");
                return;
            }
        };
    // The answer took its time: who is in the room is read again before it is spoken.
    let mut response = crate::voice_session::sayable(voice_channel_id, &spoken);
    if spoken_text(&response).is_empty()
        || generation.load(Ordering::Acquire) != epoch
        || turn.load(Ordering::Acquire) != mine
    {
        return;
    }
    let voice = settings.tts_voice().to_owned();
    let mut pcm = match crate::voice::synthesize_pcm(&tts, &voice, &response).await {
        Ok(bytes) => bytes,
        Err(error) => {
            tracing::warn!(%error, "failed to play the voice reply");
            return;
        }
    };
    // Followed from before the last look at the room, so nobody entering after it is missed.
    let entered = notices().subscribe();
    // And once more after synthesis, right before it is played.
    let now = crate::voice_session::sayable(voice_channel_id, &spoken);
    if now != response {
        response = now;
        pcm = match crate::voice::synthesize_pcm(&tts, &voice, &response).await {
            Ok(bytes) => bytes,
            Err(error) => {
                tracing::warn!(%error, "failed to play the voice reply");
                return;
            }
        };
    }
    if pcm.is_empty()
        || generation.load(Ordering::Acquire) != epoch
        || turn.load(Ordering::Acquire) != mine
    {
        return;
    }
    let samples = pcm_bytes_to_samples(&pcm);
    let input = pcm_input(OPENAI_PCM_RATE, u32::from(OPENAI_PCM_CHANNELS), &samples);
    let playing = driver.lock().await.play_input(input);
    if spoken.private && response == spoken.text {
        let length = Duration::from_secs_f64(
            samples.len() as f64 / (f64::from(OPENAI_PCM_RATE) * f64::from(OPENAI_PCM_CHANNELS)),
        );
        crate::running_bot::spawn(guard_private_clip(
            driver,
            playing,
            entered,
            length,
            voice_channel_id,
            tts,
            voice,
        ));
    }
}

#[cfg(feature = "hub-voice")]
async fn still_playing(playing: &songbird::tracks::TrackHandle) -> bool {
    matches!(
        playing.get_info().await,
        Ok(songbird::tracks::TrackState {
            playing: songbird::tracks::PlayMode::Play | songbird::tracks::PlayMode::Pause,
            ..
        })
    )
}

/// What a gateway update says about who is in a voice channel.
#[cfg(any(feature = "hub-voice", test))]
#[derive(Debug, PartialEq, Eq)]
enum RoomChange {
    None,
    /// Someone may have entered: the room is read again.
    Maybe,
    /// No more updates come.
    Gone,
}

#[cfg(any(feature = "hub-voice", test))]
fn room_change(
    update: &Result<VoiceGatewayUpdate, broadcast::error::RecvError>,
    voice_channel_id: u64,
) -> RoomChange {
    match update {
        Ok(VoiceGatewayUpdate::State { channel_id, .. })
            if *channel_id == Some(voice_channel_id) =>
        {
            RoomChange::Maybe
        }
        Ok(_) => RoomChange::None,
        // Missed updates: the room is read as it is now.
        Err(broadcast::error::RecvError::Lagged(_)) => RoomChange::Maybe,
        Err(broadcast::error::RecvError::Closed) => RoomChange::Gone,
    }
}

/// Stops a private answer while it plays as soon as someone else enters the room, and says only
/// that the answer is in the owner's supervisor chat.
#[cfg(feature = "hub-voice")]
async fn guard_private_clip(
    driver: Arc<Mutex<songbird::Driver>>,
    playing: songbird::tracks::TrackHandle,
    mut entered: broadcast::Receiver<VoiceGatewayUpdate>,
    length: Duration,
    voice_channel_id: u64,
    tts: crate::voice::SpeechEndpoint,
    voice: String,
) {
    // The nominal length first; then the track itself says whether it still plays, so a clip
    // that started late is guarded to its real end.
    let ends = tokio::time::sleep(length);
    tokio::pin!(ends);
    loop {
        let update = tokio::select! {
            () = &mut ends => {
                if still_playing(&playing).await {
                    ends.as_mut().reset(tokio::time::Instant::now() + Duration::from_secs(1));
                    continue;
                }
                return;
            }
            update = entered.recv() => update,
        };
        match room_change(&update, voice_channel_id) {
            RoomChange::None => continue,
            // Nobody can say any more who is in the room: unknown counts as others.
            RoomChange::Gone => {}
            RoomChange::Maybe => {
                if crate::voice_session::listeners_now(voice_channel_id)
                    == crate::voice_session::Listeners::Owner
                {
                    continue;
                }
            }
        }
        if let Err(error) = playing.stop() {
            tracing::warn!(%error, "a private voice answer was not stopped");
        }
        let notice = crate::voice_session::answer_kept_private();
        match crate::voice::synthesize_pcm(&tts, &voice, &notice).await {
            Ok(pcm) if !pcm.is_empty() => {
                let samples = pcm_bytes_to_samples(&pcm);
                let input = pcm_input(OPENAI_PCM_RATE, u32::from(OPENAI_PCM_CHANNELS), &samples);
                driver.lock().await.play_input(input);
            }
            Ok(_) => {}
            Err(error) => {
                tracing::warn!(%error, "the notice of a stopped voice answer was not spoken")
            }
        }
        return;
    }
}

#[cfg(feature = "hub-voice")]
fn pcm_input(sample_rate: u32, channels: u32, samples: &[i16]) -> songbird::input::Input {
    let adapter = songbird::input::RawAdapter::new(
        std::io::Cursor::new(pcm_f32_bytes(samples)),
        sample_rate,
        channels,
    );
    adapter.into()
}

#[cfg(any(feature = "hub-voice", test))]
fn pcm_f32_bytes(samples: &[i16]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(samples.len() * 4);
    for sample in samples {
        let unit = f32::from(*sample) / 32768.0;
        bytes.extend_from_slice(&unit.to_le_bytes());
    }
    bytes
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Voice states that do not show the owner in the channel are unknown and count as others;
    /// only the owner alone (with the bot) is private.
    #[test]
    fn unknown_voice_states_count_as_others_in_the_room() {
        let (guild, channel, owner) = (4401, 77, 5);
        assert!(
            others_in(guild, channel, owner),
            "no states read for the guild"
        );
        STATES.with(|states| states.entry(guild).or_default().insert(9, channel));
        assert!(
            others_in(guild, channel, owner),
            "the owner's own state is missing"
        );
        STATES.with(|states| {
            let users = states.entry(guild).or_default();
            users.remove(&9);
            users.insert(owner, channel);
        });
        assert!(!others_in(guild, channel, owner), "the owner alone");
        STATES.with(|states| states.entry(guild).or_default().insert(6, channel));
        assert!(others_in(guild, channel, owner), "someone joined");
        STATES.with(|states| states.remove(&guild));
    }

    /// Someone entering the channel, or updates that were missed, make a playing private answer
    /// read the room again; other channels and other updates do not.
    #[test]
    fn an_entry_into_the_channel_reads_the_room_again() {
        let state = |channel_id| {
            Ok(VoiceGatewayUpdate::State {
                guild_id: 1,
                user_id: 6,
                session_id: "s".into(),
                channel_id,
            })
        };
        assert_eq!(room_change(&state(Some(77)), 77), RoomChange::Maybe);
        assert_eq!(room_change(&state(Some(78)), 77), RoomChange::None);
        assert_eq!(room_change(&state(None), 77), RoomChange::None);
        assert_eq!(
            room_change(&Err(broadcast::error::RecvError::Lagged(3)), 77),
            RoomChange::Maybe
        );
        assert_eq!(
            room_change(&Err(broadcast::error::RecvError::Closed), 77),
            RoomChange::Gone
        );
    }

    /// A call whose driver never lets go of its lock does not hold up the hub that closes.
    #[tokio::test(start_paused = true)]
    async fn a_stuck_driver_does_not_hold_up_the_end_of_the_calls() {
        let driver = Arc::new(Mutex::new(songbird::Driver::new(
            songbird::Config::default(),
        )));
        let _stuck = driver.lock().await;
        let (stop, stopped) = watch::channel(false);
        let call = LiveCall {
            stop,
            generation: Arc::default(),
            driver: Arc::clone(&driver),
        };
        CALLS.with(|calls| calls.insert(1, call));
        tokio::time::timeout(LEAVE_WAIT * 2, end_calls())
            .await
            .expect("the close goes on");
        assert!(*stopped.borrow(), "the call was told to stop");
        assert!(CALLS.with(|calls| calls.is_empty()));
    }

    #[test]
    fn pcm_frames_become_interleaved_f32() {
        let bytes = pcm_f32_bytes(&[0, 16384, -16384]);
        assert_eq!(bytes.len(), 12);
        assert_eq!(f32::from_le_bytes(bytes[4..8].try_into().unwrap()), 0.5);
        assert_eq!(f32::from_le_bytes(bytes[8..12].try_into().unwrap()), -0.5);
    }

    #[tokio::test]
    async fn a_voice_server_update_completes_the_connection() {
        let mut notices = notices().subscribe();
        let guild = 900_000_000 + (std::process::id() as u64);
        let bot = 7u64;
        observe(&serde_json::json!({
            "op": 0,
            "t": "VOICE_STATE_UPDATE",
            "d": {
                "guild_id": guild.to_string(),
                "user_id": bot.to_string(),
                "session_id": "sess",
                "channel_id": "42"
            }
        }));
        observe(&serde_json::json!({
            "op": 0,
            "t": "VOICE_SERVER_UPDATE",
            "d": {
                "guild_id": guild.to_string(),
                "token": "tok",
                "endpoint": "example.discord.media:443"
            }
        }));
        let (session, endpoint, token) =
            collect_voice_connection(&mut notices, guild, bot, Duration::from_secs(2))
                .await
                .unwrap();
        assert_eq!(session, "sess");
        assert_eq!(endpoint, "example.discord.media:443");
        assert_eq!(token, "tok");
    }
}
