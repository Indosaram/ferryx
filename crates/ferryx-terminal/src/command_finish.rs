//! Finds long shell commands that ended, from the shell's OSC 133 marks.
//!
//! A command starts at `133;C` and ends at `133;D`. Some shell integrations send no `D`, so the
//! next primary prompt ends it too. Nothing is found when the shell sends no marks.

use std::time::{Duration, Instant};

use ferryx_native_vt::{ProgramStatusEvent, PromptKind};
use serde::{Deserialize, Serialize};

/// Shorter commands end before anyone looks away.
pub const COMMAND_FINISH_MIN_DURATION: Duration = Duration::from_secs(10);

/// A command that ran for at least [`COMMAND_FINISH_MIN_DURATION`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FinishedCommand {
    /// Untrusted text from the shell; empty when it sent no command line.
    pub command: String,
    /// `None` when the shell did not report one.
    pub exit_code: Option<i32>,
    pub duration_ms: u64,
}

#[derive(Debug, Default)]
pub struct CommandFinishTracker {
    running: Option<(String, Instant)>,
    finished: Option<FinishedCommand>,
}

impl CommandFinishTracker {
    /// Applies one parser event received at `now`.
    pub fn observe(&mut self, event: &ProgramStatusEvent, now: Instant) {
        match event {
            ProgramStatusEvent::OutputStart { command } => {
                self.running = Some((command.clone(), now));
            }
            ProgramStatusEvent::CommandEnd { exit_code } => self.finish(*exit_code, now),
            ProgramStatusEvent::PromptStart(PromptKind::Primary) => self.finish(None, now),
            ProgramStatusEvent::PromptStart(
                PromptKind::Right | PromptKind::Continuation | PromptKind::Secondary,
            )
            | ProgramStatusEvent::Report(_)
            | ProgramStatusEvent::Reset => {}
        }
    }

    fn finish(&mut self, exit_code: Option<i32>, now: Instant) {
        let Some((command, started)) = self.running.take() else {
            return;
        };
        let duration = now.saturating_duration_since(started);
        if duration >= COMMAND_FINISH_MIN_DURATION {
            self.finished = Some(FinishedCommand {
                command,
                exit_code,
                duration_ms: u64::try_from(duration.as_millis()).unwrap_or(u64::MAX),
            });
        }
    }

    /// The newest command that finished since the last call.
    pub fn take_finished(&mut self) -> Option<FinishedCommand> {
        self.finished.take()
    }

    /// Forgets the running command: replayed output may hold its end, so its duration is unknown.
    pub fn forget_running(&mut self) {
        self.running = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn output_start(command: &str) -> ProgramStatusEvent {
        ProgramStatusEvent::OutputStart {
            command: command.to_string(),
        }
    }

    fn command_end(exit_code: Option<i32>) -> ProgramStatusEvent {
        ProgramStatusEvent::CommandEnd { exit_code }
    }

    #[test]
    fn only_a_command_past_the_threshold_is_reported_and_only_once() {
        let mut tracker = CommandFinishTracker::default();
        let start = Instant::now();
        let short = COMMAND_FINISH_MIN_DURATION - Duration::from_millis(1);

        tracker.observe(&output_start("ls"), start);
        tracker.observe(&command_end(Some(0)), start + short);
        assert_eq!(tracker.take_finished(), None);

        tracker.observe(&output_start("make"), start);
        tracker.observe(&command_end(Some(2)), start + COMMAND_FINISH_MIN_DURATION);
        // The prompt that follows `D` ends nothing.
        tracker.observe(
            &ProgramStatusEvent::PromptStart(PromptKind::Primary),
            start + COMMAND_FINISH_MIN_DURATION * 2,
        );
        assert_eq!(
            tracker.take_finished(),
            Some(FinishedCommand {
                command: "make".to_string(),
                exit_code: Some(2),
                duration_ms: 10_000,
            })
        );
        assert_eq!(tracker.take_finished(), None);
    }

    #[test]
    fn a_primary_prompt_ends_a_command_whose_shell_sends_no_end_mark() {
        let mut tracker = CommandFinishTracker::default();
        let start = Instant::now();
        let end = start + COMMAND_FINISH_MIN_DURATION;

        tracker.observe(&output_start("make"), start);
        tracker.observe(
            &ProgramStatusEvent::PromptStart(PromptKind::Continuation),
            end,
        );
        assert_eq!(tracker.take_finished(), None);
        tracker.observe(&ProgramStatusEvent::PromptStart(PromptKind::Primary), end);
        assert_eq!(
            tracker.take_finished().map(|finished| finished.exit_code),
            Some(None)
        );
    }

    #[test]
    fn an_end_without_a_start_reports_nothing() {
        let mut tracker = CommandFinishTracker::default();
        let start = Instant::now();
        tracker.observe(&command_end(Some(130)), start);
        tracker.observe(&output_start("make"), start);
        tracker.forget_running();
        tracker.observe(&command_end(Some(0)), start + COMMAND_FINISH_MIN_DURATION);
        assert_eq!(tracker.take_finished(), None);
    }
}
