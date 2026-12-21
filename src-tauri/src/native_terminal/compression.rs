//! Idle scrollback compression scheduling for libghostty-vt terminals.
//!
//! libghostty-vt compresses cold scrollback pages only when the embedder asks: it exposes an
//! opaque activity token and a bounded incremental compression step, and creates no timer or
//! thread of its own (`ghostty/vt/terminal.h`, "Scrollback Compression"). The scheduler decides
//! when the owner of a terminal runs the next step; the owner runs it while it already holds the
//! terminal exclusively, because a step is not thread-safe with any other access to the terminal.

use std::time::{Duration, Instant};

use super::engine::TerminalEngine;
use super::error::NativeTerminalError;

/// How long a terminal must stay quiet before its scrollback is compressed.
pub const COMPRESSION_IDLE_DELAY: Duration = Duration::from_secs(2);

/// Pause between incremental steps of one pass. A step compresses at most one page; the pause
/// lets output, rendering and input take the terminal between steps.
pub const COMPRESSION_STEP_INTERVAL: Duration = Duration::from_millis(8);

/// Longest a terminal fed by continuous output waits before a pass starts anyway. Each output still
/// restarts the idle delay, but never past this bound from the first output the last pass did not
/// see, so a session that never goes quiet for [`COMPRESSION_IDLE_DELAY`] is still compressed.
pub const STREAMING_COMPRESSION_MAX_DELAY: Duration = Duration::from_secs(20);

/// Scheduling result of one incremental compression step.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompressionStep {
    /// Compression cannot free memory on this platform; it is never scheduled again.
    Unsupported,
    /// More work remains in this pass; run another step while the terminal stays idle.
    Pending,
    /// The pass finished; nothing to do until the terminal changes.
    Complete,
}

/// Memory held by a terminal, copied from `GhosttyTerminalMemoryUsage`.
///
/// Resident bytes are the physical memory the pages use now (a compressed page counts only its
/// compressed size) and are the figure to budget against. Image bytes are not part of the
/// resident figure. The alternate screen reports zero until a program first switches to it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct MemoryUsage {
    pub compression_supported: bool,
    pub primary_pages: u64,
    pub primary_virtual_bytes: u64,
    pub primary_resident_bytes: u64,
    pub primary_compressed_pages: u64,
    pub primary_compressed_bytes: u64,
    pub primary_image_bytes: u64,
    pub alternate_pages: u64,
    pub alternate_virtual_bytes: u64,
    pub alternate_resident_bytes: u64,
    pub alternate_compressed_pages: u64,
    pub alternate_compressed_bytes: u64,
    pub alternate_image_bytes: u64,
}

/// Decides when the next idle compression step of one terminal is due.
///
/// Activity arms the scheduler [`COMPRESSION_IDLE_DELAY`] ahead and every later activity pushes
/// that deadline back. Once due, the owner runs one step per wakeup through
/// [`CompressionScheduler::run_due_step`]: a pending pass stays armed
/// [`COMPRESSION_STEP_INTERVAL`] ahead, a complete pass disarms, and an unsupported platform
/// disarms for good.
#[derive(Debug, Clone)]
pub struct CompressionScheduler {
    supported: bool,
    due_at: Option<Instant>,
    /// A pass is in progress: the last step reported pending work.
    continuing: bool,
    /// Activity token observed at the last step.
    activity: Option<u64>,
    /// First streaming activity since the last pass ended, which bounds how long further activity
    /// may postpone the next pass.
    first_uncompressed_activity: Option<Instant>,
}

impl Default for CompressionScheduler {
    fn default() -> Self {
        Self {
            supported: true,
            due_at: None,
            continuing: false,
            activity: None,
            first_uncompressed_activity: None,
        }
    }
}

impl CompressionScheduler {
    /// Records terminal activity at `now`: the idle delay restarts from here.
    pub fn mark_activity(&mut self, now: Instant) {
        if self.supported {
            self.due_at = Some(now + COMPRESSION_IDLE_DELAY);
            self.continuing = false;
        }
    }

    /// Starts a pass at `now` without waiting out the idle delay. Used for a pane hidden long
    /// enough that compressing it no longer competes with rendering or input; the pass then runs
    /// step by step to completion like any idle pass.
    pub fn arm_now(&mut self, now: Instant) {
        if self.supported {
            self.due_at = Some(now);
            self.continuing = false;
        }
    }

    /// Records activity on a terminal whose scrollback is compressed regardless of output (a pane
    /// hidden past its release delay). An armed pass keeps its deadline instead of moving back by
    /// the idle delay, and the next step does not treat the changed activity token as a reason to
    /// restart. A finished pass is armed again one step interval ahead for the new output.
    pub fn mark_background_activity(&mut self, now: Instant) {
        if self.supported {
            self.due_at.get_or_insert(now + COMPRESSION_STEP_INTERVAL);
            self.continuing = false;
        }
    }

    /// Drops any scheduled step until the next activity.
    pub fn disarm(&mut self) {
        self.due_at = None;
        self.continuing = false;
        self.first_uncompressed_activity = None;
    }

    /// Records activity on a terminal nobody looks at directly (the daemon's headless mirror),
    /// whose output may never pause for the idle delay. Activity restarts the idle delay as
    /// [`Self::mark_activity`] does, but never past [`STREAMING_COMPRESSION_MAX_DELAY`] after the
    /// first activity the last pass did not cover. Once output has kept coming for the idle delay
    /// the pass is armed straight at that bound, so the owner sleeps once instead of waking every
    /// time the idle deadline moves. A pass already due keeps its deadline, and so does a deadline
    /// armed later than the one this activity would set (the window an inline pass opened), so
    /// output never pulls an owner's sleep in. The next step does not treat the changed activity
    /// token as a reason to restart a pass, so a pass under continuous output still runs to
    /// completion.
    ///
    /// Returns true when this activity armed a scheduler that had nothing scheduled, so an owner
    /// parked until the next activity must be woken; false when a deadline was already armed.
    pub fn mark_streaming_activity(&mut self, now: Instant) -> bool {
        if !self.supported {
            return false;
        }
        let was_unarmed = self.due_at.is_none();
        let first = *self.first_uncompressed_activity.get_or_insert(now);
        let max_deadline = first + STREAMING_COMPRESSION_MAX_DELAY;
        let next_due = if now.saturating_duration_since(first) >= COMPRESSION_IDLE_DELAY {
            max_deadline
        } else {
            (now + COMPRESSION_IDLE_DELAY).min(max_deadline)
        };
        if !self.due_at.is_some_and(|due| due <= now || due >= next_due) {
            self.due_at = Some(next_due);
        }
        self.continuing = false;
        was_unarmed && self.due_at.is_some()
    }

    /// Time from `now` until the next step is due (zero when overdue), or `None` when nothing
    /// is scheduled.
    pub fn next_wakeup(&self, now: Instant) -> Option<Duration> {
        if !self.supported {
            return None;
        }
        self.due_at.map(|due| due.saturating_duration_since(now))
    }

    /// Whether a step is due at `now`.
    pub fn is_due(&self, now: Instant) -> bool {
        self.supported && self.due_at.is_some_and(|due| now >= due)
    }

    /// Whether compression can still run here; false for good once a step reported
    /// [`CompressionStep::Unsupported`].
    pub fn is_supported(&self) -> bool {
        self.supported
    }

    /// Runs one incremental step on `engine` when one is due at `now`.
    ///
    /// `enabled` is the user's `scrollback-compression` preference; when it is off the scheduler
    /// disarms without touching the terminal. The caller must hold `engine` exclusively. A failed
    /// step disarms the scheduler so a broken terminal cannot keep waking its owner.
    pub fn run_due_step<E: TerminalEngine + ?Sized>(
        &mut self,
        now: Instant,
        enabled: bool,
        engine: &mut E,
    ) -> Result<Option<CompressionStep>, NativeTerminalError> {
        if !self.is_due(now) {
            return Ok(None);
        }
        if !enabled {
            self.disarm();
            return Ok(None);
        }
        let outcome = self.step(now, engine);
        if outcome.is_err() {
            self.disarm();
        }
        outcome
    }

    /// [`Self::run_due_step`], then up to `max_steps - 1` further steps at the same `now` while
    /// the pass stays pending, so an owner nothing else waits on drains a pass in a few wakeups
    /// instead of one per page. Stops at the first step that is not pending; a pass still pending
    /// after `max_steps` stays armed [`COMPRESSION_STEP_INTERVAL`] ahead.
    pub fn run_due_steps<E: TerminalEngine + ?Sized>(
        &mut self,
        now: Instant,
        enabled: bool,
        max_steps: usize,
        engine: &mut E,
    ) -> Result<Option<CompressionStep>, NativeTerminalError> {
        let mut last = self.run_due_step(now, enabled, engine)?;
        for _ in 1..max_steps {
            if last != Some(CompressionStep::Pending) {
                break;
            }
            last = self.step(now, engine).inspect_err(|_| self.disarm())?;
        }
        Ok(last)
    }

    /// Whether a streaming terminal's owner should run a pass inline, on the output path, at
    /// `now`: output has kept coming for [`STREAMING_COMPRESSION_MAX_DELAY`] less one idle delay
    /// since the first activity the last pass did not cover. That is before the scheduled
    /// deadline, so a publisher that compresses here keeps a separate driver asleep.
    pub fn is_streaming_inline_due(&self, now: Instant) -> bool {
        self.supported
            && self.first_uncompressed_activity.is_some_and(|first| {
                now.saturating_duration_since(first)
                    >= STREAMING_COMPRESSION_MAX_DELAY.saturating_sub(COMPRESSION_IDLE_DELAY)
            })
    }

    /// Runs up to `max_steps` steps of a pass on `engine` when [`Self::is_streaming_inline_due`]
    /// holds at `now`, for an owner that compresses from its output path. `enabled` is the
    /// `scrollback-compression` preference; when it is off the scheduler disarms without touching
    /// the terminal. A failed step disarms.
    ///
    /// A pass that completes opens the next streaming window at `now` with its deadline armed
    /// [`STREAMING_COMPRESSION_MAX_DELAY`] ahead instead of disarming, so the next output does not
    /// count as arming an idle scheduler and wake a parked driver. A pass still pending after
    /// `max_steps` keeps its streaming window open, so the next output runs the next batch inline,
    /// and is armed one idle delay ahead instead of one step interval, so a driver only finishes
    /// it once output stops.
    pub fn run_streaming_inline_steps<E: TerminalEngine + ?Sized>(
        &mut self,
        now: Instant,
        enabled: bool,
        max_steps: usize,
        engine: &mut E,
    ) -> Result<Option<CompressionStep>, NativeTerminalError> {
        if !self.is_streaming_inline_due(now) {
            return Ok(None);
        }
        if !enabled {
            self.disarm();
            return Ok(None);
        }
        // Streaming output changes the activity token between steps; that is not a reason to
        // restart the pass.
        self.continuing = false;
        let mut last = self.step(now, engine).inspect_err(|_| self.disarm())?;
        for _ in 1..max_steps {
            if last != Some(CompressionStep::Pending) {
                break;
            }
            last = self.step(now, engine).inspect_err(|_| self.disarm())?;
        }
        match last {
            Some(CompressionStep::Complete) => {
                self.first_uncompressed_activity = Some(now);
                self.due_at = Some(now + STREAMING_COMPRESSION_MAX_DELAY);
                self.continuing = false;
            }
            Some(CompressionStep::Pending) => {
                self.due_at = Some(now + COMPRESSION_IDLE_DELAY);
                self.continuing = false;
            }
            Some(CompressionStep::Unsupported) | None => {}
        }
        Ok(last)
    }

    fn step<E: TerminalEngine + ?Sized>(
        &mut self,
        now: Instant,
        engine: &mut E,
    ) -> Result<Option<CompressionStep>, NativeTerminalError> {
        let activity = engine.compression_activity()?;
        if !self.should_step(now, activity) {
            return Ok(None);
        }
        let step = engine.compress_step()?;
        self.record(now, step);
        Ok(Some(step))
    }

    /// A changed activity token in the middle of a pass means the terminal changed without
    /// output (resize, scrolling): restart the idle delay instead of stepping.
    fn should_step(&mut self, now: Instant, activity: u64) -> bool {
        let changed = self.continuing && self.activity != Some(activity);
        self.activity = Some(activity);
        if changed {
            self.due_at = Some(now + COMPRESSION_IDLE_DELAY);
            self.continuing = false;
        }
        !changed
    }

    fn record(&mut self, now: Instant, step: CompressionStep) {
        match step {
            CompressionStep::Pending => {
                self.continuing = true;
                self.due_at = Some(now + COMPRESSION_STEP_INTERVAL);
            }
            CompressionStep::Complete => self.disarm(),
            CompressionStep::Unsupported => {
                self.supported = false;
                self.disarm();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::native_terminal::NativeTerminal;

    #[test]
    fn compression_scheduler_never_wakes_before_any_activity() {
        let scheduler = CompressionScheduler::default();
        let now = Instant::now();
        assert_eq!(scheduler.next_wakeup(now), None);
        assert!(!scheduler.is_due(now + Duration::from_secs(3600)));
    }

    #[test]
    fn compression_scheduler_activity_restarts_the_idle_delay() {
        let mut scheduler = CompressionScheduler::default();
        let start = Instant::now();
        scheduler.mark_activity(start);
        assert_eq!(scheduler.next_wakeup(start), Some(COMPRESSION_IDLE_DELAY));
        assert_eq!(
            scheduler.next_wakeup(start + Duration::from_millis(500)),
            Some(Duration::from_millis(1500))
        );
        assert!(!scheduler.is_due(start + Duration::from_millis(1999)));
        assert!(scheduler.is_due(start + COMPRESSION_IDLE_DELAY));
        assert_eq!(
            scheduler.next_wakeup(start + Duration::from_secs(5)),
            Some(Duration::ZERO)
        );

        let later = start + Duration::from_millis(1500);
        scheduler.mark_activity(later);
        assert!(!scheduler.is_due(start + COMPRESSION_IDLE_DELAY));
        assert!(scheduler.is_due(later + COMPRESSION_IDLE_DELAY));
    }

    #[test]
    fn compression_scheduler_continues_pending_passes_and_disarms_on_complete() {
        let mut scheduler = CompressionScheduler::default();
        let start = Instant::now();
        scheduler.mark_activity(start);
        let due = start + COMPRESSION_IDLE_DELAY;

        assert!(scheduler.should_step(due, 7));
        scheduler.record(due, CompressionStep::Pending);
        assert_eq!(scheduler.next_wakeup(due), Some(COMPRESSION_STEP_INTERVAL));
        let next = due + COMPRESSION_STEP_INTERVAL;
        assert!(scheduler.is_due(next));

        assert!(scheduler.should_step(next, 7));
        scheduler.record(next, CompressionStep::Complete);
        assert_eq!(scheduler.next_wakeup(next), None);
    }

    #[test]
    fn compression_scheduler_token_change_mid_pass_restarts_the_idle_delay() {
        let mut scheduler = CompressionScheduler::default();
        let start = Instant::now();
        scheduler.mark_activity(start);
        let due = start + COMPRESSION_IDLE_DELAY;
        assert!(scheduler.should_step(due, 1));
        scheduler.record(due, CompressionStep::Pending);

        let next = due + COMPRESSION_STEP_INTERVAL;
        assert!(
            !scheduler.should_step(next, 2),
            "a changed token must not step"
        );
        assert_eq!(scheduler.next_wakeup(next), Some(COMPRESSION_IDLE_DELAY));
        // The restarted wait is a fresh idle period, not a continuation.
        assert!(scheduler.should_step(next + COMPRESSION_IDLE_DELAY, 3));
    }

    #[test]
    fn compression_scheduler_arm_now_is_due_at_once_and_respects_unsupported() {
        let mut scheduler = CompressionScheduler::default();
        let now = Instant::now();
        scheduler.arm_now(now);
        assert!(
            scheduler.is_due(now),
            "a hidden-pane pass must not wait out the idle delay"
        );
        assert_eq!(scheduler.next_wakeup(now), Some(Duration::ZERO));

        assert!(scheduler.should_step(now, 0));
        scheduler.record(now, CompressionStep::Unsupported);
        scheduler.arm_now(now);
        assert_eq!(scheduler.next_wakeup(now), None);
    }

    #[test]
    fn compression_scheduler_background_activity_never_pushes_an_armed_pass_back() {
        let mut scheduler = CompressionScheduler::default();
        let start = Instant::now();
        scheduler.arm_now(start);
        assert!(scheduler.should_step(start, 1));
        scheduler.record(start, CompressionStep::Pending);
        let due = start + COMPRESSION_STEP_INTERVAL;

        scheduler.mark_background_activity(start + Duration::from_millis(1));
        assert!(
            scheduler.is_due(due),
            "output must not move the pass back by the idle delay"
        );
        assert!(
            scheduler.should_step(due, 2),
            "a changed token must not restart the pass"
        );
        scheduler.record(due, CompressionStep::Complete);
        assert_eq!(scheduler.next_wakeup(due), None);

        scheduler.mark_background_activity(due);
        assert_eq!(scheduler.next_wakeup(due), Some(COMPRESSION_STEP_INTERVAL));
    }

    #[test]
    fn compression_scheduler_stops_for_good_when_unsupported() {
        let mut scheduler = CompressionScheduler::default();
        let start = Instant::now();
        scheduler.mark_activity(start);
        let due = start + COMPRESSION_IDLE_DELAY;
        assert!(scheduler.should_step(due, 0));
        scheduler.record(due, CompressionStep::Unsupported);

        scheduler.mark_activity(due);
        assert_eq!(scheduler.next_wakeup(due), None);
        assert!(!scheduler.is_due(due + Duration::from_secs(3600)));
    }

    #[test]
    fn compression_scheduler_streaming_burst_waits_for_the_idle_delay() {
        let mut scheduler = CompressionScheduler::default();
        let start = Instant::now();
        scheduler.mark_streaming_activity(start);
        scheduler.mark_streaming_activity(start + Duration::from_secs(1));

        assert!(!scheduler.is_due(start + Duration::from_secs(2)));
        assert_eq!(
            scheduler.next_wakeup(start + Duration::from_secs(2)),
            Some(Duration::from_secs(1)),
            "the burst moved the pass to one idle delay after its last output"
        );
        assert!(scheduler.is_due(start + Duration::from_secs(3)));
    }

    #[test]
    fn compression_scheduler_continuous_streaming_is_compressed_at_the_streaming_max_delay() {
        let mut scheduler = CompressionScheduler::default();
        let start = Instant::now();
        for second in 0..=STREAMING_COMPRESSION_MAX_DELAY.as_secs() {
            let at = start + Duration::from_secs(second);
            assert!(
                !scheduler.is_due(at) || at >= start + STREAMING_COMPRESSION_MAX_DELAY,
                "due early at {second}s"
            );
            scheduler.mark_streaming_activity(at);
        }
        let mut now = start + STREAMING_COMPRESSION_MAX_DELAY;
        assert!(
            scheduler.is_due(now),
            "1 Hz output must not postpone the pass forever"
        );
        assert!(!scheduler.is_due(now - Duration::from_millis(1)));

        // The pass starts, and output keeps arriving between its steps with a new token each
        // time: every step still runs, and the pass ends.
        let mut token = 0;
        for _ in 0..4 {
            assert!(scheduler.is_due(now));
            token += 1;
            assert!(scheduler.should_step(now, token));
            scheduler.record(now, CompressionStep::Pending);
            now += Duration::from_millis(4);
            scheduler.mark_streaming_activity(now);
            now += Duration::from_millis(4);
        }
        assert!(scheduler.is_due(now));
        assert!(scheduler.should_step(now, token + 1));
        scheduler.record(now, CompressionStep::Complete);

        assert_eq!(scheduler.next_wakeup(now), None);
        assert_eq!(scheduler.first_uncompressed_activity, None);
        // The next output opens a fresh window.
        scheduler.mark_streaming_activity(now);
        assert_eq!(scheduler.first_uncompressed_activity, Some(now));
        assert_eq!(scheduler.next_wakeup(now), Some(COMPRESSION_IDLE_DELAY));
    }

    #[test]
    fn compression_scheduler_sustained_streaming_sleeps_until_the_max_delay() {
        let mut scheduler = CompressionScheduler::default();
        let start = Instant::now();
        assert!(
            scheduler.mark_streaming_activity(start),
            "the first activity arms an idle scheduler"
        );
        assert!(
            !scheduler.mark_streaming_activity(start + Duration::from_secs(1)),
            "an armed scheduler needs no wakeup"
        );
        assert!(!scheduler.mark_streaming_activity(start + COMPRESSION_IDLE_DELAY));

        let now = start + COMPRESSION_IDLE_DELAY;
        assert_eq!(
            scheduler.next_wakeup(now),
            Some(STREAMING_COMPRESSION_MAX_DELAY - COMPRESSION_IDLE_DELAY),
            "output that lasted the idle delay arms the pass at the streaming bound"
        );
        for second in 3..STREAMING_COMPRESSION_MAX_DELAY.as_secs() {
            let at = start + Duration::from_secs(second);
            assert!(!scheduler.mark_streaming_activity(at));
            assert_eq!(
                scheduler.next_wakeup(at),
                Some(STREAMING_COMPRESSION_MAX_DELAY - Duration::from_secs(second)),
                "later output must not move the deadline at {second}s"
            );
        }
        assert!(scheduler.is_due(start + STREAMING_COMPRESSION_MAX_DELAY));

        scheduler.disarm();
        assert!(
            scheduler.mark_streaming_activity(start + STREAMING_COMPRESSION_MAX_DELAY),
            "a disarmed scheduler is armed again by the next activity"
        );

        let mut unsupported = CompressionScheduler::default();
        unsupported.record(start, CompressionStep::Unsupported);
        assert!(!unsupported.mark_streaming_activity(start));
    }

    #[test]
    fn compression_scheduler_streaming_inline_pass_rearms_the_next_window() {
        let mut terminal = NativeTerminal::new(80, 24).unwrap();
        let mut scheduler = CompressionScheduler::default();
        let start = Instant::now();
        let inline_at = start + STREAMING_COMPRESSION_MAX_DELAY - COMPRESSION_IDLE_DELAY;
        let early = inline_at - Duration::from_millis(1);
        assert!(!scheduler.is_streaming_inline_due(inline_at));
        for second in 0..STREAMING_COMPRESSION_MAX_DELAY.as_secs() {
            let at = start + Duration::from_secs(second);
            assert_eq!(
                scheduler.is_streaming_inline_due(at),
                at >= inline_at,
                "inline due at {second}s"
            );
            scheduler.mark_streaming_activity(at);
        }
        assert!(!scheduler.is_streaming_inline_due(early));
        assert!(scheduler.is_streaming_inline_due(inline_at));
        assert!(
            !scheduler.is_due(inline_at),
            "the inline pass runs before the scheduled deadline"
        );

        // Early: nothing runs.
        assert_eq!(
            scheduler
                .run_streaming_inline_steps(early, true, 64, &mut terminal)
                .unwrap(),
            None
        );

        let mut now = inline_at;
        let mut last = scheduler
            .run_streaming_inline_steps(now, true, 64, &mut terminal)
            .unwrap();
        while last == Some(CompressionStep::Pending) {
            now += COMPRESSION_STEP_INTERVAL;
            last = scheduler
                .run_streaming_inline_steps(now, true, 64, &mut terminal)
                .unwrap();
        }
        match last.expect("a due inline pass must step") {
            CompressionStep::Complete => {
                assert_eq!(scheduler.first_uncompressed_activity, Some(now));
                assert_eq!(
                    scheduler.next_wakeup(now),
                    Some(STREAMING_COMPRESSION_MAX_DELAY),
                    "a completed inline pass arms the next window instead of disarming"
                );
                assert!(!scheduler.is_streaming_inline_due(now));
                assert!(
                    !scheduler.mark_streaming_activity(now + Duration::from_secs(1)),
                    "output after an inline pass must not wake a parked driver"
                );
                assert_eq!(
                    scheduler.next_wakeup(now + Duration::from_secs(1)),
                    Some(STREAMING_COMPRESSION_MAX_DELAY - Duration::from_secs(1)),
                    "output must not pull the next window back to the idle delay"
                );
            }
            CompressionStep::Unsupported => {
                assert!(!scheduler.is_supported());
                assert_eq!(scheduler.next_wakeup(now), None);
                assert!(!scheduler.is_streaming_inline_due(now));
            }
            CompressionStep::Pending => unreachable!(),
        }

        // The preference off disarms without stepping.
        let mut disabled = CompressionScheduler::default();
        disabled.mark_streaming_activity(start);
        assert_eq!(
            disabled
                .run_streaming_inline_steps(inline_at, false, 64, &mut terminal)
                .unwrap(),
            None
        );
        assert_eq!(disabled.next_wakeup(inline_at), None);
        assert_eq!(disabled.first_uncompressed_activity, None);

        // An unsupported platform never runs inline.
        let mut unsupported = CompressionScheduler::default();
        unsupported.mark_streaming_activity(start);
        unsupported.record(start, CompressionStep::Unsupported);
        assert!(!unsupported.is_streaming_inline_due(inline_at));
        assert_eq!(
            unsupported
                .run_streaming_inline_steps(inline_at, true, 64, &mut terminal)
                .unwrap(),
            None
        );
    }

    #[test]
    fn compression_scheduler_pending_inline_batch_is_finished_by_the_next_output() {
        let mut terminal = NativeTerminal::new(80, 24).unwrap();
        terminal.set_scrollback_limit_lines(Some(50_000)).unwrap();
        let mut input = String::with_capacity(20_000 * 64);
        for i in 0..20_000 {
            input.push_str(&format!(
                "line {i:06} repeated and compressible terminal history\r\n"
            ));
        }
        terminal.feed_str(&input).unwrap();

        let mut scheduler = CompressionScheduler::default();
        let start = Instant::now();
        scheduler.mark_streaming_activity(start);
        let mut now = start + STREAMING_COMPRESSION_MAX_DELAY - COMPRESSION_IDLE_DELAY;
        let mut pending_batches = 0;
        loop {
            let last = scheduler
                .run_streaming_inline_steps(now, true, 1, &mut terminal)
                .unwrap();
            match last.expect("a due inline batch must step") {
                CompressionStep::Pending => {
                    pending_batches += 1;
                    assert!(pending_batches < 100_000, "the pass never completed");
                    assert!(
                        scheduler.is_streaming_inline_due(now),
                        "a pending inline pass keeps its streaming window open"
                    );
                    assert_eq!(
                        scheduler.next_wakeup(now),
                        Some(COMPRESSION_IDLE_DELAY),
                        "a pending inline pass waits the idle delay, not the step interval"
                    );
                    let next = now + Duration::from_secs(1);
                    assert!(!scheduler.mark_streaming_activity(next));
                    assert_eq!(
                        scheduler.next_wakeup(next),
                        Some(COMPRESSION_IDLE_DELAY - Duration::from_secs(1)),
                        "output must not move a pending inline pass's deadline"
                    );
                    now = next;
                }
                CompressionStep::Complete => break,
                CompressionStep::Unsupported => {
                    assert!(!scheduler.is_supported());
                    assert_eq!(scheduler.next_wakeup(now), None);
                    return;
                }
            }
        }
        assert!(
            pending_batches > 0,
            "20,000 rows of scrollback take more than one single-page step"
        );
        assert_eq!(
            scheduler.next_wakeup(now),
            Some(STREAMING_COMPRESSION_MAX_DELAY)
        );
        assert!(!scheduler.is_streaming_inline_due(now));
    }

    #[test]
    fn compression_scheduler_streaming_activity_keeps_an_already_due_pass() {
        let mut scheduler = CompressionScheduler::default();
        let start = Instant::now();
        scheduler.mark_streaming_activity(start);
        let due = start + COMPRESSION_IDLE_DELAY;
        let late = due + Duration::from_millis(5);
        scheduler.mark_streaming_activity(late);
        assert_eq!(
            scheduler.next_wakeup(late),
            Some(Duration::ZERO),
            "a due pass is not pushed back"
        );
    }

    #[test]
    fn compression_scheduler_skips_and_disarms_when_the_preference_is_off() {
        let mut terminal = NativeTerminal::new(80, 24).unwrap();
        let mut scheduler = CompressionScheduler::default();
        let start = Instant::now();
        scheduler.mark_activity(start);
        let due = start + COMPRESSION_IDLE_DELAY;

        assert_eq!(
            scheduler.run_due_step(due, false, &mut terminal).unwrap(),
            None
        );
        assert_eq!(scheduler.next_wakeup(due), None);
    }

    #[test]
    fn compression_scheduler_runs_one_step_on_a_real_terminal_only_when_due() {
        let mut terminal = NativeTerminal::new(80, 24).unwrap();
        let mut scheduler = CompressionScheduler::default();
        let start = Instant::now();
        scheduler.mark_activity(start);

        let early = start + Duration::from_millis(100);
        assert_eq!(
            scheduler.run_due_step(early, true, &mut terminal).unwrap(),
            None
        );

        let due = start + COMPRESSION_IDLE_DELAY;
        let step = scheduler
            .run_due_step(due, true, &mut terminal)
            .unwrap()
            .expect("a due step must run");
        let expected_wakeup = match step {
            CompressionStep::Pending => Some(COMPRESSION_STEP_INTERVAL),
            CompressionStep::Complete | CompressionStep::Unsupported => None,
        };
        assert_eq!(scheduler.next_wakeup(due), expected_wakeup);
    }
}
