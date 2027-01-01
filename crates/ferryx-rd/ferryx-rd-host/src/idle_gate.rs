//! Decides which captured pictures are worth encoding, on every OS.
//!
//! Policy, in order of precedence:
//!
//! 1. A picture that changed is always encoded. If the screen had been still for
//!    [`IDLE_AFTER`], it is encoded as a keyframe (the *wake keyframe*), so a viewer that
//!    lost the tail of the previous burst recovers with the first new picture. The wake
//!    keyframe covers the whole picture: it overrides the dirty-rect skip and is never
//!    narrowed to the damaged area.
//! 2. A picture that did not change (nothing presented, no damage, or equal pixels) is skipped
//!    before the encoder sees it. Dirty rects do not narrow the encode: no encoder this
//!    crate drives exposes a per-block QP map or ROI control (see the capability notes in
//!    `encode_vt.rs`, `encode_windows.rs`, `encode_windows_hw.rs` and `encode_linux.rs`).
//! 3. Once the screen has been still for [`IDLE_AFTER`], the same picture is encoded
//!    [`REFINEMENT_FRAMES`] more times, [`REFINEMENT_INTERVAL`] apart, so rate control can
//!    spend the free bits on sharpness. After that no video is sent until rule 1 applies.
//!
//! Every frame header tells the viewer whether rule 3 is in force (`FrameHeader::screen_idle`,
//! from [`IdleGate::idle_since`]), so its bitrate control never has to guess why video stopped.
//!
//! A keyframe the viewer asks for while the screen is still has no new picture to ride on, so
//! the loops submit the last picture again (`refresh`).

use std::time::{Duration, Instant};

/// How long a picture must stay unchanged before video stops. Longer than one second on
/// purpose: a clock that redraws every second must not turn each tick into a wake keyframe.
pub(crate) const IDLE_AFTER: Duration = Duration::from_millis(1500);
pub(crate) const REFINEMENT_FRAMES: u8 = 2;
pub(crate) const REFINEMENT_INTERVAL: Duration = Duration::from_millis(150);
/// Until the encoder has produced its first keyframe the picture is repeated at this pace.
const STARTUP_REPEAT: Duration = Duration::from_millis(33);
/// Clients without `DIRECT_PATH_ECHO` leave the direct path after three silent seconds of a
/// Windows host, so those keep the 2 Hz repeats they were built against.
#[cfg(any(target_os = "windows", test))]
pub(crate) const LEGACY_KEEPALIVE: Duration = Duration::from_millis(500);

/// Clock-injected so every capture loop, and the tests, run the same decisions.
pub(crate) struct IdleGate {
    keepalive: Option<Duration>,
    /// When the picture last changed; `None` before the first picture.
    changed_at: Option<Instant>,
    submitted_at: Option<Instant>,
    /// When the first picture of the current still screen was submitted.
    idle_since: Option<Instant>,
    refinements: u8,
    submitted: u64,
    skipped: u64,
}

impl IdleGate {
    pub fn new(keepalive: Option<Duration>) -> Self {
        Self {
            keepalive,
            changed_at: None,
            submitted_at: None,
            idle_since: None,
            refinements: 0,
            submitted: 0,
            skipped: 0,
        }
    }

    /// The picture changed and must be encoded; returns whether it is a wake keyframe.
    pub fn changed(&mut self, now: Instant) -> bool {
        let wake = self
            .changed_at
            .is_some_and(|at| now.saturating_duration_since(at) >= IDLE_AFTER);
        self.changed_at = Some(now);
        self.idle_since = None;
        self.refinements = 0;
        self.submit(now);
        wake
    }

    /// The picture is the same as before; returns whether to encode it again anyway.
    /// `ready`: the encoder has produced a keyframe. `refresh`: a forced keyframe waits for
    /// a picture.
    pub fn unchanged(&mut self, now: Instant, ready: bool, refresh: bool) -> bool {
        let Some(changed_at) = self.changed_at else {
            return false;
        };
        let due = self.next_due(ready).is_some_and(|at| now >= at);
        if !due && !refresh {
            self.skipped += 1;
            return false;
        }
        if due && ready {
            self.refinements = (self.refinements + 1).min(REFINEMENT_FRAMES);
        }
        if now.saturating_duration_since(changed_at) >= IDLE_AFTER {
            self.idle_since.get_or_insert(now);
        }
        self.submit(now);
        true
    }

    /// Pictures submitted at or after this show a still screen; `None` while it is active.
    pub fn idle_since(&self) -> Option<Instant> {
        self.idle_since
    }

    /// When the unchanged picture is due again; `None` while video is stopped.
    pub fn next_due(&self, ready: bool) -> Option<Instant> {
        let (changed_at, submitted_at) = (self.changed_at?, self.submitted_at?);
        if !ready {
            return Some(submitted_at + STARTUP_REPEAT);
        }
        if self.refinements < REFINEMENT_FRAMES {
            return Some(submitted_at.max(changed_at + IDLE_AFTER) + REFINEMENT_INTERVAL);
        }
        self.keepalive.map(|interval| submitted_at + interval)
    }

    fn submit(&mut self, now: Instant) {
        self.submitted_at = Some(now);
        self.submitted += 1;
    }
}

impl Drop for IdleGate {
    fn drop(&mut self) {
        tracing::debug!(
            submitted = self.submitted,
            skipped = self.skipped,
            "capture stopped; unchanged pictures were skipped"
        );
    }
}

/// [`IdleGate`] plus the last picture, for capture backends whose pictures can be kept and
/// submitted again.
#[cfg(any(target_os = "windows", target_os = "linux", test))]
pub(crate) struct FramePump<T> {
    gate: IdleGate,
    last: Option<T>,
}

#[cfg(any(target_os = "windows", target_os = "linux", test))]
impl<T: Clone> FramePump<T> {
    pub fn new(keepalive: Option<Duration>) -> Self {
        Self {
            gate: IdleGate::new(keepalive),
            last: None,
        }
    }

    pub fn last(&self) -> Option<&T> {
        self.last.as_ref()
    }

    /// Gives up the kept picture, e.g. so its buffer can be updated in place.
    #[cfg(target_os = "windows")]
    pub fn release(&mut self) {
        self.last = None;
    }

    /// Returns `false` once the pipeline has stopped.
    pub fn changed(
        &mut self,
        handoff: &super::native_pipeline::Handoff<T>,
        frame: T,
        now: Instant,
    ) -> bool {
        let wake = self.gate.changed(now);
        handoff.set_idle_since(self.gate.idle_since());
        self.last = Some(frame.clone());
        handoff.publish_frame(frame, wake)
    }

    /// Returns `false` once the pipeline has stopped. `repeat` restamps the kept picture.
    pub fn unchanged(
        &mut self,
        handoff: &super::native_pipeline::Handoff<T>,
        now: Instant,
        repeat: impl FnOnce(&T) -> T,
    ) -> bool {
        let Some(last) = &self.last else {
            return !handoff.is_stopped();
        };
        let refresh = handoff.take_refresh();
        if !self
            .gate
            .unchanged(now, handoff.keyframe_emitted(), refresh)
        {
            return !handoff.is_stopped();
        }
        handoff.set_idle_since(self.gate.idle_since());
        handoff.publish_frame(repeat(last), false)
    }
}

#[cfg(test)]
mod tests {
    use super::super::native_pipeline::{run_encoder, Encoder, Handoff};
    use super::*;

    const FRAME: Duration = Duration::from_millis(10);

    /// Capture seam: one picture id per 10 ms tick, encoded by a fake encoder that returns one
    /// packet per submitted picture, on a simulated clock.
    struct Rig {
        now: Instant,
        handoff: Handoff<u32>,
        pump: FramePump<u32>,
        forced: bool,
        /// (time, picture, keyframe) per packet.
        packets: Vec<(Instant, u32, bool)>,
    }

    impl Rig {
        fn new(keepalive: Option<Duration>) -> Self {
            Self {
                now: Instant::now(),
                handoff: Handoff::new(),
                pump: FramePump::new(keepalive),
                forced: true,
                packets: Vec::new(),
            }
        }

        fn tick(&mut self, picture: u32) {
            if self.pump.last() == Some(&picture) {
                assert!(self.pump.unchanged(&self.handoff, self.now, |last| *last));
            } else {
                assert!(self.pump.changed(&self.handoff, picture, self.now));
            }
            self.encode();
            self.now += FRAME;
        }

        fn encode(&mut self) {
            while let Some(work) = self.handoff.try_next() {
                self.forced |= work.controls.force_keyframe;
                if let Some(picture) = work.frame {
                    let key = std::mem::take(&mut self.forced);
                    if key {
                        self.handoff.mark_keyframe_emitted();
                    }
                    self.packets.push((self.now, picture, key));
                }
            }
        }

        fn run(&mut self, picture: u32, duration: Duration) {
            let end = self.now + duration;
            while self.now < end {
                self.tick(picture);
            }
        }
    }

    #[test]
    fn unchanged_screen_sends_two_refinements_then_no_video() {
        let mut rig = Rig::new(None);
        let start = rig.now;
        rig.run(1, IDLE_AFTER + 2 * REFINEMENT_INTERVAL + FRAME);
        let sent: Vec<_> = rig
            .packets
            .iter()
            .map(|(at, _, key)| (at.duration_since(start), *key))
            .collect();
        assert_eq!(
            sent,
            [
                (Duration::ZERO, true),
                (IDLE_AFTER + REFINEMENT_INTERVAL, false),
                (IDLE_AFTER + 2 * REFINEMENT_INTERVAL, false),
            ]
        );
        // From here on: zero packets per second, for a whole simulated minute.
        rig.packets.clear();
        rig.run(1, Duration::from_secs(60));
        assert!(rig.packets.is_empty());
    }

    #[test]
    fn first_change_after_idle_is_a_keyframe_in_the_same_tick() {
        let mut rig = Rig::new(None);
        rig.run(1, Duration::from_secs(10));
        rig.packets.clear();
        let changed_at = rig.now;
        rig.tick(2);
        assert_eq!(rig.packets, [(changed_at, 2, true)]);
        // The stream is active again: following changes are ordinary frames.
        rig.tick(3);
        assert_eq!(rig.packets[1], (changed_at + FRAME, 3, false));
    }

    #[test]
    fn idle_is_signaled_from_the_first_refinement_until_the_next_change() {
        let mut rig = Rig::new(None);
        let start = rig.now;
        rig.run(1, IDLE_AFTER + REFINEMENT_INTERVAL);
        assert_eq!(rig.handoff.idle_since(), None);
        let idle_at = start + IDLE_AFTER + REFINEMENT_INTERVAL;
        rig.run(1, Duration::from_secs(60));
        assert_eq!(rig.handoff.idle_since(), Some(idle_at));
        // A keyframe the viewer asks for shows the same still screen.
        assert!(rig.handoff.control(true, None));
        rig.encode();
        rig.run(1, FRAME);
        assert_eq!(rig.handoff.idle_since(), Some(idle_at));
        rig.tick(2);
        assert_eq!(rig.handoff.idle_since(), None);
    }

    #[test]
    fn slow_video_is_never_signaled_as_idle() {
        let mut rig = Rig::new(None);
        for picture in 0..10 {
            rig.run(picture, Duration::from_secs(1));
            assert_eq!(rig.handoff.idle_since(), None);
        }
    }

    #[test]
    fn change_during_refinement_also_wakes_with_a_keyframe() {
        let mut rig = Rig::new(None);
        rig.run(1, IDLE_AFTER + REFINEMENT_INTERVAL + FRAME);
        assert_eq!(rig.packets.len(), 2);
        rig.tick(2);
        let (_, picture, key) = rig.packets[2];
        assert_eq!((picture, key), (2, true));
    }

    #[test]
    fn a_picture_that_changes_every_second_never_goes_idle() {
        let mut rig = Rig::new(None);
        for second in 0..10 {
            rig.run(second, Duration::from_secs(1));
        }
        assert_eq!(rig.packets.len(), 10);
        assert_eq!(rig.packets.iter().filter(|(_, _, key)| *key).count(), 1);
    }

    #[test]
    fn static_screen_skips_at_least_99_percent_of_captures() {
        let mut rig = Rig::new(None);
        rig.run(1, Duration::from_secs(60));
        let gate = &rig.pump.gate;
        assert_eq!(gate.submitted + gate.skipped, 6000);
        assert_eq!(gate.submitted, 3);
        assert!(gate.skipped as f64 / 6000.0 > 0.99);
        // A moving picture is never skipped.
        let mut moving = Rig::new(None);
        for picture in 0..100 {
            moving.tick(picture);
        }
        assert_eq!(moving.pump.gate.skipped, 0);
        assert_eq!(moving.packets.len(), 100);
    }

    #[test]
    fn keyframe_request_while_idle_resends_the_kept_picture_once() {
        let mut rig = Rig::new(None);
        rig.run(7, Duration::from_secs(10));
        rig.packets.clear();
        assert!(rig.handoff.control(true, None));
        rig.encode();
        let asked_at = rig.now;
        rig.run(7, Duration::from_secs(10));
        assert_eq!(rig.packets, [(asked_at, 7, true)]);
    }

    #[test]
    fn startup_repeats_until_the_encoder_emits_a_keyframe() {
        let mut gate = IdleGate::new(None);
        let start = Instant::now();
        assert!(!gate.unchanged(start, false, true), "no picture yet");
        assert!(!gate.changed(start));
        let almost = start + STARTUP_REPEAT - Duration::from_millis(1);
        assert!(!gate.unchanged(almost, false, false));
        assert!(gate.unchanged(start + STARTUP_REPEAT, false, false));
        assert!(!gate.unchanged(start + 2 * STARTUP_REPEAT, true, false));
    }

    #[test]
    fn legacy_clients_keep_two_repeats_per_second() {
        let mut rig = Rig::new(Some(LEGACY_KEEPALIVE));
        rig.run(1, Duration::from_secs(10));
        rig.packets.clear();
        rig.run(1, Duration::from_secs(10));
        assert_eq!(rig.packets.len(), 20);
        assert!(rig.packets.iter().all(|(_, _, key)| !key));
    }

    /// The same through the production encoder loop instead of the rig's.
    #[test]
    fn wake_keyframe_reaches_the_encoder_with_its_picture() {
        struct Recorder(bool);
        impl Encoder<u32> for Recorder {
            type Output = (u32, bool);
            type Error = ();
            fn force_keyframe(&mut self) {
                self.0 = true;
            }
            fn bitrate(&mut self, _: u32) -> Result<Vec<Self::Output>, ()> {
                Ok(Vec::new())
            }
            fn encode(&mut self, frame: u32) -> Result<Vec<Self::Output>, ()> {
                Ok(vec![(frame, std::mem::take(&mut self.0))])
            }
        }
        let handoff = Handoff::new();
        let mut pump = FramePump::new(None);
        let start = Instant::now();
        pump.changed(&handoff, 1, start);
        let mut packets = Vec::new();
        run_encoder(
            &handoff,
            || Ok(Recorder(false)),
            |packet| {
                packets.push(packet);
                // The next capture happens once the previous picture is out.
                packets.len() == 1 && pump.changed(&handoff, 2, start + IDLE_AFTER)
            },
        )
        .unwrap();
        assert_eq!(packets, [(1, false), (2, true)]);
    }
}
