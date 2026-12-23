//! Decides when the macOS host rebuilds its audio capture, and does so without holding up the
//! session. ScreenCaptureKit hands out audio buffers without a break, silent ones too, whatever the
//! screen does. When coreaudiod restarts they stop for good and nothing reports an error, so a gap
//! is the only sign.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use tracing::{info, warn};

/// Buffers come every 20 ms; this long without one means the capture is dead.
const STALL: Duration = Duration::from_secs(1);
/// Wait after the first attempt that brought no sound; doubles with each further one.
const FIRST_RETRY: Duration = Duration::from_millis(500);
/// Longest wait between attempts, kept for as long as the session lives.
const SLOW_RETRY: Duration = Duration::from_secs(60);
/// Attempts before the wait has grown to [`SLOW_RETRY`]. Later ones are not logged.
const QUICK_ATTEMPTS: u32 = 8;
/// Sound for this long makes the next stall a new incident.
const HEALTHY: Duration = Duration::from_secs(10);

#[derive(Debug, PartialEq, Eq)]
enum StallAction {
    Wait,
    /// Rebuild the capture now; the number of this attempt.
    Restart(u32),
}

#[derive(Debug, Default)]
struct AudioStall {
    /// Last buffer; none until the first, so a host without audio is left alone.
    last_audio: Option<Instant>,
    /// Start of the current unbroken run of buffers.
    flowing_since: Option<Instant>,
    attempts: u32,
    next_attempt: Option<Instant>,
}

impl AudioStall {
    /// Records a buffer. True when it ends a stall that needed a restart.
    fn on_audio(&mut self, now: Instant) -> bool {
        self.last_audio = Some(now);
        let recovered = self.flowing_since.is_none() && self.attempts > 0;
        let since = *self.flowing_since.get_or_insert(now);
        if now.saturating_duration_since(since) >= HEALTHY {
            self.attempts = 0;
            self.next_attempt = None;
        }
        recovered
    }

    fn poll(&mut self, now: Instant) -> StallAction {
        let Some(last) = self.last_audio else {
            return StallAction::Wait;
        };
        if now.saturating_duration_since(last) < STALL {
            return StallAction::Wait;
        }
        self.flowing_since = None;
        if self.next_attempt.is_some_and(|at| now < at) {
            return StallAction::Wait;
        }
        self.attempts = self.attempts.saturating_add(1);
        StallAction::Restart(self.attempts)
    }

    /// The attempt [`Self::poll`] asked for is over, whether or not the capture started.
    fn attempted(&mut self, now: Instant) {
        let doublings = self.attempts.clamp(1, QUICK_ATTEMPTS) - 1;
        self.next_attempt = Some(now + (FIRST_RETRY * 2_u32.pow(doublings)).min(SLOW_RETRY));
    }

    /// How long the audio thread may block for the next buffer without missing a stall.
    fn poll_interval(&self) -> Duration {
        if self.last_audio.is_some() {
            Duration::from_millis(100)
        } else {
            Duration::from_secs(1)
        }
    }
}

/// The right to run a restart attempt. The whole process has one: macOS can hold an attempt up
/// past the end of its session, and more of them would only pile up behind it.
struct Slot(&'static AtomicBool);

impl Slot {
    fn take(busy: &'static AtomicBool) -> Option<Self> {
        // Not `then_some`: that would make, and so drop, a slot that was not taken.
        (!busy.swap(true, Ordering::AcqRel)).then(|| Self(busy))
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

/// A started capture and the queue its audio arrives in.
type Started<S, A> = (S, mpsc::Receiver<A>);
/// Where the outcome of an attempt arrives.
type Outcome<S, A, E> = mpsc::Receiver<Result<Started<S, A>, E>>;

/// Starts a capture on a thread of its own, after dropping the one it replaces. If the session is
/// gone by the time it is up, nobody takes it and it is dropped, and so stopped, on that thread.
fn attempt<S: Send + 'static, A: Send + 'static, E: Send + 'static>(
    slot: Slot,
    replaced: Option<Started<S, A>>,
    start: impl FnOnce() -> Result<Started<S, A>, E> + Send + 'static,
) -> std::io::Result<Outcome<S, A, E>> {
    let (sender, result) = mpsc::sync_channel(1);
    thread::Builder::new()
        .name("ferryx-rd-host-macos-audio-restart".into())
        .spawn(move || {
            // Released last, when nothing of this attempt is left.
            let _slot = slot;
            drop(replaced);
            let _ = sender.send(start());
        })?;
    Ok(result)
}

/// Hands every audio buffer to `deliver` until `stopped` or `deliver` says no more, and has
/// `start` make a stand-in when `main` runs dry. Never waits for `start`.
pub(crate) fn run<S: Send + 'static, A: Send + 'static, E: std::fmt::Display + Send + 'static>(
    main: &mpsc::Receiver<A>,
    busy: &'static AtomicBool,
    clock: impl Fn() -> Instant,
    stopped: impl Fn() -> bool,
    start: impl Fn() -> Result<Started<S, A>, E> + Clone + Send + 'static,
    mut deliver: impl FnMut(A) -> bool,
) {
    let mut stall = AudioStall::default();
    // The capture that took over the audio once the main one lost it.
    let mut replacement: Option<Started<S, A>> = None;
    let mut pending: Option<(u32, Outcome<S, A, E>)> = None;
    while !stopped() {
        if let Some((number, result)) = &pending {
            let outcome = result.try_recv();
            if !matches!(outcome, Err(mpsc::TryRecvError::Empty)) {
                match outcome {
                    Ok(Ok(started)) => replacement = Some(started),
                    Ok(Err(error)) if *number <= QUICK_ATTEMPTS => {
                        warn!(%error, "host audio restart failed")
                    }
                    Ok(Err(_)) => {}
                    Err(_) => warn!("host audio restart worker panicked"),
                }
                stall.attempted(clock());
                pending = None;
            }
        } else if let Some(slot) = Slot::take(busy) {
            if let StallAction::Restart(number) = stall.poll(clock()) {
                if number <= QUICK_ATTEMPTS {
                    warn!(number, "host audio capture stopped; restarting it");
                }
                if number == QUICK_ATTEMPTS {
                    warn!("no host audio yet; from now on trying once a minute");
                }
                match attempt(slot, replacement.take(), start.clone()) {
                    Ok(result) => pending = Some((number, result)),
                    Err(error) => {
                        warn!(%error, "host audio restart worker did not start");
                        stall.attempted(clock());
                    }
                }
            }
        }
        let audio = match &replacement {
            Some((_, audio)) => audio,
            None => main,
        };
        match audio.recv_timeout(stall.poll_interval()) {
            Ok(buffer) => {
                if stall.on_audio(clock()) {
                    info!("host audio capture is back");
                }
                if !deliver(buffer) {
                    break;
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    const BUFFER: Duration = Duration::from_millis(20);

    /// Feeds buffers for `length`, polling as the audio thread does; returns the time after it.
    fn play(stall: &mut AudioStall, from: Instant, length: Duration) -> Instant {
        let mut now = from;
        while now < from + length {
            stall.on_audio(now);
            now += BUFFER;
            assert_eq!(stall.poll(now), StallAction::Wait);
        }
        now
    }

    /// Polls without a buffer until something other than `Wait` comes, for at most `limit`.
    fn next_action(
        stall: &mut AudioStall,
        from: Instant,
        limit: Duration,
    ) -> Option<(Instant, StallAction)> {
        let mut now = from;
        while now < from + limit {
            match stall.poll(now) {
                StallAction::Wait => now += Duration::from_millis(100),
                action => return Some((now, action)),
            }
        }
        None
    }

    #[test]
    fn buffers_without_a_break_never_restart_the_capture() {
        let mut stall = AudioStall::default();
        play(&mut stall, Instant::now(), Duration::from_secs(600));
    }

    #[test]
    fn a_host_that_never_had_audio_is_left_alone() {
        let mut stall = AudioStall::default();
        let hour = Duration::from_secs(3600);
        assert_eq!(next_action(&mut stall, Instant::now(), hour), None);
        assert_eq!(stall.poll_interval(), Duration::from_secs(1));
    }

    #[test]
    fn a_stall_restarts_fast_and_again_when_the_service_was_not_ready() {
        let mut stall = AudioStall::default();
        let stopped = play(&mut stall, Instant::now(), Duration::from_secs(1));
        assert!(stall.poll_interval() < STALL);
        let (first, action) = next_action(&mut stall, stopped, Duration::from_secs(2)).unwrap();
        assert_eq!(action, StallAction::Restart(1));
        stall.attempted(first);
        let (second, action) = next_action(&mut stall, first, Duration::from_secs(2)).unwrap();
        assert_eq!(action, StallAction::Restart(2));
        assert!(second - stopped < Duration::from_secs(2));
        stall.attempted(second);
        assert!(stall.on_audio(second + BUFFER), "the return is reported");
        assert!(!stall.on_audio(second + BUFFER * 2), "once");
    }

    #[test]
    fn missing_audio_is_tried_ever_less_often_then_once_a_minute_for_good() {
        let mut stall = AudioStall::default();
        let mut now = play(&mut stall, Instant::now(), Duration::from_secs(1));
        let mut waits = Vec::new();
        for attempt in 1..=QUICK_ATTEMPTS + 60 {
            let (at, action) = next_action(&mut stall, now, Duration::from_secs(120)).unwrap();
            assert_eq!(action, StallAction::Restart(attempt));
            waits.push(at - now);
            stall.attempted(at);
            now = at;
        }
        let (quick, slow) = waits[1..].split_at(QUICK_ATTEMPTS as usize - 1);
        assert!(quick.windows(2).all(|pair| pair[0] < pair[1]));
        assert!(slow.iter().all(|wait| *wait == SLOW_RETRY));
        assert!(stall.on_audio(now + BUFFER), "a late return is reported");
    }

    #[test]
    fn a_stall_after_a_late_return_restarts_at_once_again() {
        let mut stall = AudioStall::default();
        let mut now = play(&mut stall, Instant::now(), Duration::from_secs(1));
        for _ in 0..QUICK_ATTEMPTS * 2 {
            now = next_action(&mut stall, now, SLOW_RETRY * 2).unwrap().0;
            stall.attempted(now);
        }
        let stopped = play(&mut stall, now, HEALTHY + BUFFER * 2);
        let (_, action) = next_action(&mut stall, stopped, Duration::from_secs(2)).unwrap();
        assert_eq!(action, StallAction::Restart(1));
    }

    #[test]
    fn a_stall_after_steady_sound_starts_over() {
        let mut stall = AudioStall::default();
        let mut now = Instant::now();
        for _ in 0..QUICK_ATTEMPTS * 2 {
            let stopped = play(&mut stall, now, HEALTHY + BUFFER * 2);
            let (at, action) = next_action(&mut stall, stopped, Duration::from_secs(2)).unwrap();
            assert_eq!(action, StallAction::Restart(1));
            stall.attempted(at);
            now = at;
        }
    }

    #[test]
    fn sound_that_keeps_breaking_off_is_restarted_ever_less_often() {
        let mut stall = AudioStall::default();
        let mut now = Instant::now();
        for attempt in 1..=QUICK_ATTEMPTS + 2 {
            let stopped = play(&mut stall, now, Duration::from_millis(200));
            let (at, action) = next_action(&mut stall, stopped, Duration::from_secs(120)).unwrap();
            assert_eq!(action, StallAction::Restart(attempt));
            if attempt > QUICK_ATTEMPTS {
                assert!(at - now >= SLOW_RETRY);
            }
            stall.attempted(at);
            now = at;
        }
    }

    const BOUND: Duration = Duration::from_secs(5);

    /// Stands for a capture stream; reports when it is dropped, which is what stops a real one.
    struct Stream(u32, mpsc::Sender<u32>);

    impl Drop for Stream {
        fn drop(&mut self) {
            let _ = self.1.send(self.0);
        }
    }

    type Attempt = Result<Started<Stream, u32>, &'static str>;

    /// `run` on a thread of its own, under a clock the test moves. A start reports itself in
    /// `starts` and is held up until the test sends its result to `release`.
    struct Session {
        now: Arc<Mutex<Instant>>,
        stop: Arc<AtomicBool>,
        main: mpsc::Sender<u32>,
        starts: mpsc::Receiver<()>,
        release: mpsc::Sender<Attempt>,
        heard: mpsc::Receiver<u32>,
        /// One message each time the loop comes round.
        rounds: mpsc::Receiver<()>,
        ended: mpsc::Receiver<()>,
    }

    impl Session {
        fn new(busy: &'static AtomicBool) -> Self {
            let now = Arc::new(Mutex::new(Instant::now()));
            let stop = Arc::new(AtomicBool::new(false));
            let (main, main_rx) = mpsc::channel();
            let (starts_tx, starts) = mpsc::channel();
            let (release, release_rx) = mpsc::channel::<Attempt>();
            let release_rx = Arc::new(Mutex::new(release_rx));
            let (heard_tx, heard) = mpsc::channel();
            let (rounds_tx, rounds) = mpsc::channel();
            let (ended_tx, ended) = mpsc::channel();
            let (clock, stopped) = (Arc::clone(&now), Arc::clone(&stop));
            thread::spawn(move || {
                run(
                    &main_rx,
                    busy,
                    || *clock.lock().unwrap(),
                    || {
                        let _ = rounds_tx.send(());
                        stopped.load(Ordering::Acquire)
                    },
                    move || {
                        starts_tx.send(()).unwrap();
                        let result = release_rx.lock().unwrap().recv();
                        result.unwrap_or(Err("test over"))
                    },
                    |buffer| heard_tx.send(buffer).is_ok(),
                );
                drop(heard_tx);
                let _ = ended_tx.send(());
            });
            Self {
                now,
                stop,
                main,
                starts,
                release,
                heard,
                rounds,
                ended,
            }
        }

        fn advance(&self, by: Duration) {
            *self.now.lock().unwrap() += by;
        }

        /// Plays one buffer, then lets the sound stop.
        fn lose_audio(&self) {
            self.main.send(0).unwrap();
            assert_eq!(self.heard.recv_timeout(BOUND), Ok(0));
            // The buffer is timed before it is heard, so this makes it old.
            self.advance(STALL);
        }

        fn rounds(&self, count: usize) {
            while self.rounds.try_recv().is_ok() {}
            for _ in 0..count {
                self.rounds.recv_timeout(BOUND).unwrap();
            }
        }
    }

    #[test]
    fn a_held_up_restart_neither_delays_the_end_nor_outlives_it_with_sound() {
        static BUSY: AtomicBool = AtomicBool::new(false);
        let session = Session::new(&BUSY);
        session.lose_audio();
        session.starts.recv_timeout(BOUND).unwrap();

        session.stop.store(true, Ordering::Release);
        assert_eq!(
            session.ended.recv_timeout(BOUND),
            Ok(()),
            "the end waited for the held-up restart"
        );

        // macOS lets go after all: a stream with sound in it, and nobody left to hear it.
        let (dropped_tx, dropped) = mpsc::channel();
        let (late, audio) = mpsc::channel();
        late.send(9).unwrap();
        let stream = Stream(1, dropped_tx);
        session.release.send(Ok((stream, audio))).unwrap();
        assert_eq!(dropped.recv_timeout(BOUND), Ok(1), "it is stopped");
        assert_eq!(
            session.heard.recv_timeout(BOUND),
            Err(mpsc::RecvTimeoutError::Disconnected),
            "it was never heard"
        );
    }

    #[test]
    fn restarts_do_not_pile_up_behind_a_held_up_one() {
        static BUSY: AtomicBool = AtomicBool::new(false);
        let first = Session::new(&BUSY);
        first.lose_audio();
        first.starts.recv_timeout(BOUND).unwrap();
        first.stop.store(true, Ordering::Release);
        first.ended.recv_timeout(BOUND).unwrap();

        let next = Session::new(&BUSY);
        next.lose_audio();
        next.advance(SLOW_RETRY);
        next.rounds(3);
        assert!(next.starts.try_recv().is_err(), "a second one waits");

        first.release.send(Err("too late")).unwrap();
        next.starts.recv_timeout(BOUND).unwrap();
        next.stop.store(true, Ordering::Release);
        next.ended.recv_timeout(BOUND).unwrap();
    }

    #[test]
    fn sound_moves_to_the_new_stream_and_back_to_the_main_one_while_that_is_replaced() {
        static BUSY: AtomicBool = AtomicBool::new(false);
        let session = Session::new(&BUSY);
        let (dropped_tx, dropped) = mpsc::channel();
        session.lose_audio();
        session.starts.recv_timeout(BOUND).unwrap();
        session.main.send(1).unwrap();
        assert_eq!(session.heard.recv_timeout(BOUND), Ok(1), "still listening");

        let (second, audio) = mpsc::channel();
        second.send(2).unwrap();
        let stream = Stream(1, dropped_tx);
        session.release.send(Ok((stream, audio))).unwrap();
        assert_eq!(session.heard.recv_timeout(BOUND), Ok(2));

        // The new stream runs dry as well.
        session.advance(STALL);
        session.starts.recv_timeout(BOUND).unwrap();
        assert_eq!(dropped.recv_timeout(BOUND), Ok(1), "it was let go first");
        session.main.send(3).unwrap();
        assert_eq!(session.heard.recv_timeout(BOUND), Ok(3));
        session.stop.store(true, Ordering::Release);
        session.ended.recv_timeout(BOUND).unwrap();
    }
}
