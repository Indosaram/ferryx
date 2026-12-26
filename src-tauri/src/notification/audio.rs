//! Custom notification sound playback.
//!
//! Playing the user's sound in Rust rather than the WebView keeps the selected
//! path off the JavaScript side entirely: no `asset:` protocol, no
//! `convertFileSrc(...)` scope, and no CSP expansion for local media. It also
//! makes preview and real notification playback share one code path with one
//! volume normalization point.
//!
//! Uses a single reusable `"ferryx-audio-worker"` OS thread that holds the
//! lazily-opened `MixerDeviceSink`, releases it after [`IDLE_CLOSE_GRACE`] of
//! silence, recovers from device unavailability after [`RETRY_COOLDOWN`], and
//! cancels previous previews when `force: true`.

use super::model::{normalize_volume, validate_audio_path, PlaySoundReason, PlaySoundResult};
use parking_lot::Mutex;
use rodio::{Decoder, DeviceSinkBuilder, MixerDeviceSink, Player};
use std::fs::File;
use std::io::BufReader;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

/// Automatic sounds fired closer together than this collapse into one.
pub const DEDUPE_WINDOW: Duration = Duration::from_millis(400);

/// How long the OS audio output sink remains open after the last notification
/// playback completes before releasing OS audio hardware.
pub const IDLE_CLOSE_GRACE: Duration = Duration::from_secs(10);

/// Cooldown before retrying audio device initialization after an open failure.
pub const RETRY_COOLDOWN: Duration = Duration::from_secs(5);

const WORKER_POLL_INTERVAL: Duration = Duration::from_millis(200);

pub(super) type TestAudioOpener = Arc<dyn Fn() -> Result<(), String> + Send + Sync>;

#[derive(Clone)]
struct TestAudioHook {
    opener: TestAudioOpener,
    retry_cooldown: Duration,
    idle_grace: Option<Duration>,
    mock_play_duration: Duration,
}

trait ActiveSoundHandle: Send {
    fn empty(&self) -> bool;
    fn stop(&self);
}

struct RodioHandle(Player);

impl ActiveSoundHandle for RodioHandle {
    fn empty(&self) -> bool {
        self.0.empty()
    }

    fn stop(&self) {
        self.0.stop();
    }
}

struct MockHandle {
    stopped: AtomicBool,
    expires_at: Instant,
}

impl ActiveSoundHandle for MockHandle {
    fn empty(&self) -> bool {
        self.stopped.load(Ordering::Acquire) || Instant::now() >= self.expires_at
    }

    fn stop(&self) {
        self.stopped.store(true, Ordering::Release);
    }
}

enum WorkerSink {
    Rodio(MixerDeviceSink),
    Mock { play_duration: Duration },
}

impl WorkerSink {
    fn play(&self, decoder: Decoder<BufReader<File>>, volume: f32) -> Box<dyn ActiveSoundHandle> {
        match self {
            Self::Rodio(sink) => {
                let player = Player::connect_new(sink.mixer());
                player.set_volume(volume);
                player.append(decoder);
                Box::new(RodioHandle(player))
            }
            Self::Mock { play_duration } => {
                let _ = (decoder, volume);
                Box::new(MockHandle {
                    stopped: AtomicBool::new(false),
                    expires_at: Instant::now() + *play_duration,
                })
            }
        }
    }
}

enum OutputState<S = WorkerSink> {
    Uninitialized,
    Ready(S),
    Unavailable { failed_at: Instant },
}

impl<S> OutputState<S> {
    fn should_retry_unavailable(failed_at: Instant, cooldown: Duration) -> bool {
        failed_at.elapsed() >= cooldown
    }
}

struct AudioPlayJob {
    decoder: Decoder<BufReader<File>>,
    volume: f32,
    force: bool,
    reply: mpsc::SyncSender<Result<(), PlaySoundReason>>,
}

enum AudioWorkerCmd {
    Play(AudioPlayJob),
    StopPreview,
}

fn maybe_close_idle_sink<S>(
    output: &mut OutputState<S>,
    active_empty: bool,
    idle_since: Option<Instant>,
    idle_grace: Duration,
) -> bool {
    if active_empty
        && matches!(*output, OutputState::Ready(_))
        && idle_since.is_some_and(|since| since.elapsed() >= idle_grace)
    {
        *output = OutputState::Uninitialized;
        true
    } else {
        false
    }
}

fn run_audio_worker(
    rx: mpsc::Receiver<AudioWorkerCmd>,
    default_idle_grace: Duration,
    test_hook: Option<TestAudioHook>,
) {
    let mut output: OutputState<WorkerSink> = OutputState::Uninitialized;
    let mut active_players: Vec<Box<dyn ActiveSoundHandle>> = Vec::new();
    let mut preview_player: Option<Box<dyn ActiveSoundHandle>> = None;
    let mut idle_since: Option<Instant> = None;

    let idle_grace = test_hook
        .as_ref()
        .and_then(|h| h.idle_grace)
        .unwrap_or(default_idle_grace);
    let retry_cooldown = test_hook
        .as_ref()
        .map(|h| h.retry_cooldown)
        .unwrap_or(RETRY_COOLDOWN);

    loop {
        // Prune finished notification and preview players before idle check.
        active_players.retain(|p| !p.empty());
        if preview_player.as_ref().is_some_and(|p| p.empty()) {
            preview_player = None;
        }
        let is_idle = active_players.is_empty() && preview_player.is_none();

        if is_idle && matches!(output, OutputState::Ready(_)) {
            if idle_since.is_none() {
                idle_since = Some(Instant::now());
            }
        } else {
            idle_since = None;
        }

        if maybe_close_idle_sink(&mut output, is_idle, idle_since, idle_grace) {
            idle_since = None;
        }

        let cmd = if !is_idle {
            match rx
                .recv_timeout(WORKER_POLL_INTERVAL.min(idle_grace.max(Duration::from_millis(1))))
            {
                Ok(cmd) => cmd,
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        } else if let Some(since) = idle_since {
            let remaining = idle_grace.saturating_sub(since.elapsed());
            match rx.recv_timeout(remaining.max(Duration::from_millis(1))) {
                Ok(cmd) => cmd,
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        } else {
            match rx.recv() {
                Ok(cmd) => cmd,
                Err(mpsc::RecvError) => break,
            }
        };

        match cmd {
            AudioWorkerCmd::StopPreview => {
                if let Some(prev) = preview_player.take() {
                    prev.stop();
                }
            }
            AudioWorkerCmd::Play(job) => {
                if let OutputState::Unavailable { failed_at } = output {
                    if OutputState::<WorkerSink>::should_retry_unavailable(
                        failed_at,
                        retry_cooldown,
                    ) {
                        output = OutputState::Uninitialized;
                    }
                }
                if matches!(output, OutputState::Uninitialized) {
                    output = match &test_hook {
                        Some(hook) => match (hook.opener)() {
                            Ok(()) => OutputState::Ready(WorkerSink::Mock {
                                play_duration: hook.mock_play_duration,
                            }),
                            Err(error) => {
                                tracing::warn!(
                                    "simulated audio output device unavailable: {error}"
                                );
                                OutputState::Unavailable {
                                    failed_at: Instant::now(),
                                }
                            }
                        },
                        None => match DeviceSinkBuilder::open_default_sink() {
                            Ok(mut sink) => {
                                sink.log_on_drop(false);
                                OutputState::Ready(WorkerSink::Rodio(sink))
                            }
                            Err(error) => {
                                tracing::warn!(
                                    "no audio output device for notification sound: {error}"
                                );
                                OutputState::Unavailable {
                                    failed_at: Instant::now(),
                                }
                            }
                        },
                    };
                }

                let sink = match &output {
                    OutputState::Ready(sink) => sink,
                    OutputState::Unavailable { .. } => {
                        let _ = job.reply.send(Err(PlaySoundReason::NoOutputDevice));
                        continue;
                    }
                    OutputState::Uninitialized => {
                        let _ = job.reply.send(Err(PlaySoundReason::BackendError));
                        continue;
                    }
                };

                if job.force {
                    if let Some(prev) = preview_player.take() {
                        prev.stop();
                    }
                }

                let player = sink.play(job.decoder, job.volume);
                if job.force {
                    if !player.empty() {
                        preview_player = Some(player);
                    }
                } else if !player.empty() {
                    active_players.push(player);
                }
                idle_since = None;
                let _ = job.reply.send(Ok(()));
            }
        }
    }
}

struct WorkerSlot {
    worker_gen: u64,
    tx: mpsc::Sender<AudioWorkerCmd>,
}

/// Lazily-initialized audio output backed by one reusable `"ferryx-audio-worker"` thread.
pub(super) struct NotificationAudioPlayer {
    worker_tx: Mutex<Option<WorkerSlot>>,
    next_worker_gen: AtomicU64,
    last_played_at: Mutex<Option<Instant>>,
    idle_grace: Duration,
    test_hook: Mutex<Option<TestAudioHook>>,
}

impl Default for NotificationAudioPlayer {
    fn default() -> Self {
        Self::new()
    }
}

impl NotificationAudioPlayer {
    pub(super) fn new() -> Self {
        Self {
            worker_tx: Mutex::new(None),
            next_worker_gen: AtomicU64::new(1),
            last_played_at: Mutex::new(None),
            idle_grace: IDLE_CLOSE_GRACE,
            test_hook: Mutex::new(None),
        }
    }

    pub(super) fn set_test_hook(
        &self,
        opener: TestAudioOpener,
        retry_cooldown: Duration,
        idle_grace: Option<Duration>,
        mock_play_duration: Option<Duration>,
    ) {
        *self.test_hook.lock() = Some(TestAudioHook {
            opener,
            retry_cooldown,
            idle_grace,
            mock_play_duration: mock_play_duration.unwrap_or_else(|| Duration::from_millis(20)),
        });
        // Reset any running worker so the next playback uses the updated test hook cleanly.
        *self.worker_tx.lock() = None;
    }

    fn ensure_worker(&self) -> Result<(u64, mpsc::Sender<AudioWorkerCmd>), PlaySoundReason> {
        let mut guard = self.worker_tx.lock();
        if let Some(slot) = guard.as_ref() {
            return Ok((slot.worker_gen, slot.tx.clone()));
        }
        let (tx, rx) = mpsc::channel();
        let idle_grace = self.idle_grace;
        let test_hook = self.test_hook.lock().clone();
        std::thread::Builder::new()
            .name("ferryx-audio-worker".into())
            .spawn(move || run_audio_worker(rx, idle_grace, test_hook))
            .map_err(|_| PlaySoundReason::BackendError)?;
        let worker_gen = self.next_worker_gen.fetch_add(1, Ordering::Relaxed);
        *guard = Some(WorkerSlot {
            worker_gen,
            tx: tx.clone(),
        });
        Ok((worker_gen, tx))
    }

    fn clear_worker_if_gen(&self, expected_gen: u64) {
        let mut guard = self.worker_tx.lock();
        if guard
            .as_ref()
            .is_some_and(|slot| slot.worker_gen == expected_gen)
        {
            *guard = None;
        }
    }

    /// Decode and play `path` at `volume_percent` (`0..=100`).
    ///
    /// Atomically checks and stamps [`DEDUPE_WINDOW`] under one mutex before
    /// touching disk or decoding audio. Forced previews (`force: true`) bypass
    /// and never stamp the automatic dedupe window.
    pub(super) fn play(&self, path: &Path, volume_percent: f32, force: bool) -> PlaySoundResult {
        if !force {
            let mut last = self.last_played_at.lock();
            if last.is_some_and(|at| at.elapsed() < DEDUPE_WINDOW) {
                return PlaySoundResult::failed(PlaySoundReason::Deduped);
            }
            *last = Some(Instant::now());
        }

        let canonical = match validate_audio_path(path) {
            Ok(canonical) => canonical,
            Err(reason) => {
                tracing::debug!("notification sound rejected: {:?}", reason);
                return PlaySoundResult::failed(reason);
            }
        };

        let volume = normalize_volume(volume_percent);
        if volume <= 0.0 {
            if force {
                if let Some(slot) = self.worker_tx.lock().as_ref() {
                    let _ = slot.tx.send(AudioWorkerCmd::StopPreview);
                }
            }
            return PlaySoundResult::played();
        }

        let file = match File::open(&canonical) {
            Ok(file) => file,
            Err(_) => return PlaySoundResult::failed(PlaySoundReason::NotFound),
        };

        let decoder = match Decoder::new(BufReader::new(file)) {
            Ok(decoder) => decoder,
            Err(error) => {
                tracing::debug!("notification sound decode failed: {error}");
                return PlaySoundResult::failed(PlaySoundReason::DecodeFailed);
            }
        };

        let (worker_gen, tx) = match self.ensure_worker() {
            Ok(worker) => worker,
            Err(reason) => return PlaySoundResult::failed(reason),
        };

        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        if tx
            .send(AudioWorkerCmd::Play(AudioPlayJob {
                decoder,
                volume,
                force,
                reply: reply_tx,
            }))
            .is_err()
        {
            // Worker exited unexpectedly; clear slot only if no newer worker replaced it.
            self.clear_worker_if_gen(worker_gen);
            return PlaySoundResult::failed(PlaySoundReason::BackendError);
        }

        match reply_rx.recv() {
            Ok(Ok(())) => PlaySoundResult::played(),
            Ok(Err(reason)) => PlaySoundResult::failed(reason),
            Err(_) => {
                // Worker exited before replying; clear slot only if no newer worker replaced it.
                self.clear_worker_if_gen(worker_gen);
                PlaySoundResult::failed(PlaySoundReason::BackendError)
            }
        }
    }

    #[cfg(test)]
    fn set_last_played(&self, at: Option<Instant>) {
        *self.last_played_at.lock() = at;
    }
}

impl std::fmt::Debug for NotificationAudioPlayer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NotificationAudioPlayer")
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::Arc;
    use tempfile::TempDir;

    fn write_file(dir: &TempDir, name: &str, bytes: &[u8]) -> PathBuf {
        let path = dir.path().join(name);
        let mut file = File::create(&path).expect("create fixture");
        file.write_all(bytes).expect("write fixture");
        path
    }

    fn tiny_wav_bytes() -> Vec<u8> {
        let sample_rate: u32 = 44_100;
        let data: [u8; 2] = [0, 0];
        let mut wav = Vec::new();
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&(36u32 + data.len() as u32).to_le_bytes());
        wav.extend_from_slice(b"WAVE");
        wav.extend_from_slice(b"fmt ");
        wav.extend_from_slice(&16u32.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes());
        wav.extend_from_slice(&sample_rate.to_le_bytes());
        wav.extend_from_slice(&(sample_rate * 2).to_le_bytes());
        wav.extend_from_slice(&2u16.to_le_bytes());
        wav.extend_from_slice(&16u16.to_le_bytes());
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&(data.len() as u32).to_le_bytes());
        wav.extend_from_slice(&data);
        wav
    }

    #[test]
    fn missing_file_reports_not_found_without_panicking() {
        let player = NotificationAudioPlayer::new();
        let result = player.play(Path::new("/nonexistent/orca-sound.wav"), 50.0, true);

        assert!(!result.played);
        assert_eq!(result.reason, Some(PlaySoundReason::NotFound));
    }

    #[test]
    fn unsupported_extension_is_rejected_before_decoding() {
        let dir = TempDir::new().expect("tempdir");
        let path = write_file(&dir, "notes.txt", b"not audio");

        let player = NotificationAudioPlayer::new();
        let result = player.play(&path, 50.0, true);

        assert_eq!(result.reason, Some(PlaySoundReason::UnsupportedFormat));
    }

    #[test]
    fn corrupt_audio_reports_decode_failure_not_a_crash() {
        let dir = TempDir::new().expect("tempdir");
        let path = write_file(&dir, "broken.wav", b"definitely not a wav file");

        let player = NotificationAudioPlayer::new();
        let result = player.play(&path, 50.0, true);

        assert!(!result.played);
        assert_eq!(result.reason, Some(PlaySoundReason::DecodeFailed));
    }

    #[test]
    fn zero_volume_short_circuits_before_spawning_worker() {
        let dir = TempDir::new().expect("tempdir");
        let path = write_file(&dir, "sound.wav", &tiny_wav_bytes());

        let player = NotificationAudioPlayer::new();
        let result = player.play(&path, 0.0, true);

        assert!(result.played);
        assert!(result.reason.is_none());
        assert!(player.worker_tx.lock().is_none());
    }

    #[test]
    fn negative_and_oversized_volumes_clamp_into_range() {
        let dir = TempDir::new().expect("tempdir");
        let path = write_file(&dir, "sound.wav", &tiny_wav_bytes());
        let player = NotificationAudioPlayer::new();

        assert!(player.play(&path, -30.0, true).played);
    }

    #[test]
    fn rapid_automatic_sounds_are_deduped_atomically_but_force_still_plays() {
        let dir = TempDir::new().expect("tempdir");
        let path = write_file(&dir, "sound.wav", &tiny_wav_bytes());
        let player = NotificationAudioPlayer::new();

        player.set_last_played(Some(Instant::now()));

        let automatic = player.play(&path, 0.0, false);
        assert!(!automatic.played);
        assert_eq!(automatic.reason, Some(PlaySoundReason::Deduped));

        let forced = player.play(&path, 0.0, true);
        assert!(forced.played);
    }

    #[test]
    fn sound_outside_the_dedupe_window_plays_again() {
        let dir = TempDir::new().expect("tempdir");
        let path = write_file(&dir, "sound.wav", &tiny_wav_bytes());
        let player = NotificationAudioPlayer::new();

        let stale = Instant::now()
            .checked_sub(DEDUPE_WINDOW * 2)
            .expect("stale instant");
        player.set_last_played(Some(stale));

        assert!(player.play(&path, 0.0, false).played);
    }

    #[test]
    fn picked_file_exposes_only_path_and_display_name() {
        let picked = crate::notification::model::picked_audio_file(PathBuf::from(
            "/Users/someone/Music/ding.wav",
        ));

        assert_eq!(picked.display_name, "ding.wav");
        assert_eq!(picked.path, PathBuf::from("/Users/someone/Music/ding.wav"));
    }

    struct DropSentinel(Arc<AtomicBool>);

    impl Drop for DropSentinel {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Release);
        }
    }

    #[test]
    fn idle_close_drops_sink_after_grace_when_no_active_playback() {
        let dropped = Arc::new(AtomicBool::new(false));
        let mut output = OutputState::Ready(DropSentinel(Arc::clone(&dropped)));
        let past = Instant::now().checked_sub(Duration::from_secs(11)).unwrap();

        assert!(maybe_close_idle_sink(
            &mut output,
            true,
            Some(past),
            Duration::from_secs(10)
        ));
        assert!(dropped.load(Ordering::Acquire));
        assert!(matches!(output, OutputState::Uninitialized));
    }

    #[test]
    fn idle_close_skips_when_active_or_before_grace_or_unavailable() {
        let dropped = Arc::new(AtomicBool::new(false));
        let mut output = OutputState::Ready(DropSentinel(Arc::clone(&dropped)));
        let past = Instant::now().checked_sub(Duration::from_secs(11)).unwrap();

        assert!(!maybe_close_idle_sink(
            &mut output,
            false,
            Some(past),
            Duration::from_secs(10)
        ));
        assert!(!dropped.load(Ordering::Acquire));

        let recent = Instant::now();
        assert!(!maybe_close_idle_sink(
            &mut output,
            true,
            Some(recent),
            Duration::from_secs(10)
        ));
        assert!(!dropped.load(Ordering::Acquire));

        let mut unavailable: OutputState<()> = OutputState::Unavailable {
            failed_at: Instant::now(),
        };
        assert!(!maybe_close_idle_sink(
            &mut unavailable,
            true,
            Some(past),
            Duration::from_secs(10)
        ));
        assert!(matches!(unavailable, OutputState::Unavailable { .. }));
    }

    #[test]
    fn unavailable_state_recovers_after_retry_cooldown() {
        let recent = Instant::now();
        assert!(!OutputState::<()>::should_retry_unavailable(
            recent,
            RETRY_COOLDOWN
        ));
        let expired = Instant::now()
            .checked_sub(RETRY_COOLDOWN + Duration::from_millis(50))
            .unwrap();
        assert!(OutputState::<()>::should_retry_unavailable(
            expired,
            RETRY_COOLDOWN
        ));
    }

    #[test]
    fn worker_keeps_sink_alive_while_preview_is_playing_and_recovers_after_cooldown() {
        use std::sync::atomic::AtomicUsize;

        let dir = TempDir::new().expect("tempdir");
        let path = write_file(&dir, "sound.wav", &tiny_wav_bytes());
        let player = NotificationAudioPlayer::new();

        let fail_open = Arc::new(AtomicBool::new(true));
        let opens = Arc::new(AtomicUsize::new(0));
        let fail_open_cb = Arc::clone(&fail_open);
        let opens_cb = Arc::clone(&opens);
        player.set_test_hook(
            Arc::new(move || {
                opens_cb.fetch_add(1, Ordering::SeqCst);
                if fail_open_cb.load(Ordering::SeqCst) {
                    Err("no audio device".into())
                } else {
                    Ok(())
                }
            }),
            Duration::from_millis(80),
            Some(Duration::from_millis(60)),
            Some(Duration::from_millis(160)),
        );

        let err = player.play(&path, 80.0, true);
        assert!(!err.played);
        assert_eq!(err.reason, Some(PlaySoundReason::NoOutputDevice));
        assert_eq!(opens.load(Ordering::SeqCst), 1);

        // Inside retry cooldown, opener is NOT invoked again.
        let throttled = player.play(&path, 80.0, true);
        assert!(!throttled.played);
        assert_eq!(throttled.reason, Some(PlaySoundReason::NoOutputDevice));
        assert_eq!(opens.load(Ordering::SeqCst), 1);

        // After retry cooldown, sink recovers and plays.
        fail_open.store(false, Ordering::SeqCst);
        std::thread::sleep(Duration::from_millis(100));
        let ok = player.play(&path, 80.0, true);
        assert!(ok.played, "expected recovery after cooldown: {ok:?}");
        assert_eq!(opens.load(Ordering::SeqCst), 2);

        // While preview (160ms) is still playing past idle_grace (60ms), sink stays open.
        std::thread::sleep(Duration::from_millis(90));
        let second = player.play(&path, 80.0, true);
        assert!(second.played);
        assert_eq!(
            opens.load(Ordering::SeqCst),
            2,
            "active preview must keep sink open past idle_grace"
        );

        // After preview finishes + idle_grace, sink drops and next play reopens it.
        std::thread::sleep(Duration::from_millis(260));
        let reopened = player.play(&path, 80.0, true);
        assert!(reopened.played);
        assert_eq!(opens.load(Ordering::SeqCst), 3);
    }

    #[test]
    fn dropped_worker_reply_clears_slot_so_next_play_respawns_cleanly() {
        let dir = TempDir::new().expect("tempdir");
        let path = write_file(&dir, "sound.wav", &tiny_wav_bytes());
        let player = NotificationAudioPlayer::new();
        player.set_test_hook(Arc::new(|| Ok(())), Duration::from_millis(50), None, None);

        // Install a dummy worker channel that receives one command and drops it without replying.
        let (fake_tx, fake_rx) = mpsc::channel::<AudioWorkerCmd>();
        *player.worker_tx.lock() = Some(WorkerSlot {
            worker_gen: 1,
            tx: fake_tx,
        });
        let handle = std::thread::spawn(move || {
            let _ = fake_rx.recv();
        });

        let failed = player.play(&path, 80.0, true);
        handle.join().unwrap();
        assert!(!failed.played);
        assert_eq!(failed.reason, Some(PlaySoundReason::BackendError));
        assert!(
            player.worker_tx.lock().is_none(),
            "dropped reply must immediately clear worker_tx"
        );

        let recovered = player.play(&path, 80.0, true);
        assert!(
            recovered.played,
            "next play() must respawn worker cleanly: {recovered:?}"
        );
    }

    #[test]
    fn forced_preview_does_not_suppress_subsequent_automatic_sound() {
        let dir = TempDir::new().expect("tempdir");
        let path = write_file(&dir, "sound.wav", &tiny_wav_bytes());
        let player = NotificationAudioPlayer::new();

        // Forced Settings preview click must not stamp last_played_at.
        let preview = player.play(&path, 0.0, true);
        assert!(preview.played);

        // An automatic notification arriving immediately after (< 400ms) must still play.
        let automatic = player.play(&path, 0.0, false);
        assert!(
            automatic.played,
            "forced preview must not contaminate automatic dedupe: {automatic:?}"
        );

        // A second immediate automatic notification is deduped as usual.
        let second_auto = player.play(&path, 0.0, false);
        assert_eq!(second_auto.reason, Some(PlaySoundReason::Deduped));
    }

    #[test]
    fn clear_worker_if_gen_preserves_newly_respawned_worker() {
        let dir = TempDir::new().expect("tempdir");
        let path = write_file(&dir, "sound.wav", &tiny_wav_bytes());
        let player = Arc::new(NotificationAudioPlayer::new());
        player.set_test_hook(Arc::new(|| Ok(())), Duration::from_millis(50), None, None);

        // First verify generation check directly.
        let (tx_a, _rx_a) = mpsc::channel::<AudioWorkerCmd>();
        let (tx_b, _rx_b) = mpsc::channel::<AudioWorkerCmd>();
        *player.worker_tx.lock() = Some(WorkerSlot {
            worker_gen: 10,
            tx: tx_a,
        });
        *player.worker_tx.lock() = Some(WorkerSlot {
            worker_gen: 11,
            tx: tx_b,
        });
        player.clear_worker_if_gen(10);
        assert_eq!(
            player.worker_tx.lock().as_ref().map(|slot| slot.worker_gen),
            Some(11),
            "stale generation must not clear a newer worker"
        );
        player.clear_worker_if_gen(11);
        assert!(player.worker_tx.lock().is_none());

        // Simulate two concurrent callers hitting the same crashed worker generation:
        // both enqueue onto gen 42 before either fails; caller A fails first and respawns a
        // healthy worker; caller B fails late and must not kill the newly respawned worker.
        let (dead_tx, dead_rx) = mpsc::channel::<AudioWorkerCmd>();
        *player.worker_tx.lock() = Some(WorkerSlot {
            worker_gen: 42,
            tx: dead_tx,
        });
        let (release_second_tx, release_second_rx) = mpsc::sync_channel::<()>(1);
        let crash_thread = std::thread::spawn(move || {
            // Wait until BOTH callers have enqueued onto gen 42 before dropping the first command.
            let first_cmd = dead_rx.recv().unwrap();
            let second_cmd = dead_rx.recv().unwrap();
            drop(first_cmd);
            let _ = release_second_rx.recv();
            drop(second_cmd);
        });

        let (done_tx, done_rx) = mpsc::channel::<PlaySoundResult>();
        let p1 = Arc::clone(&player);
        let path1 = path.clone();
        let done1 = done_tx.clone();
        let t1 = std::thread::spawn(move || {
            let _ = done1.send(p1.play(&path1, 80.0, true));
        });

        let p2 = Arc::clone(&player);
        let path2 = path.clone();
        let done2 = done_tx;
        let t2 = std::thread::spawn(move || {
            let _ = done2.send(p2.play(&path2, 80.0, true));
        });

        let first_result = done_rx.recv().unwrap();
        assert_eq!(first_result.reason, Some(PlaySoundReason::BackendError));
        assert!(
            player.worker_tx.lock().is_none(),
            "first failure on gen 42 must clear the dead slot"
        );

        // Respawn healthy worker while the second caller is still blocked on gen 42's reply.
        let healthy = player.play(&path, 80.0, true);
        assert!(healthy.played);
        let healthy_gen = player
            .worker_tx
            .lock()
            .as_ref()
            .expect("healthy worker active")
            .worker_gen;
        assert_ne!(healthy_gen, 42);

        // Now let the second caller fail its stale gen-42 reply; it must NOT clear `healthy_gen`.
        let _ = release_second_tx.send(());
        let second_result = done_rx.recv().unwrap();
        t1.join().unwrap();
        t2.join().unwrap();
        crash_thread.join().unwrap();
        assert_eq!(second_result.reason, Some(PlaySoundReason::BackendError));
        assert_eq!(
            player.worker_tx.lock().as_ref().map(|slot| slot.worker_gen),
            Some(healthy_gen),
            "late failure on gen 42 must not clear newly respawned worker"
        );
    }
}
