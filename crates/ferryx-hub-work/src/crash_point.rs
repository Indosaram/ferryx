//! Crash points for the end-to-end restart script. A release build never reads them.

use std::fs::OpenOptions;
use std::io::ErrorKind;

use crate::Command;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum At {
    Committed,
    BeforeEffect,
}

impl At {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Committed => "committed",
            Self::BeforeEffect => "before-effect",
        }
    }
}

impl Command {
    /// The command as `FERRYX_WORK_CRASH_AT` names it.
    #[must_use]
    pub const fn name(&self) -> &'static str {
        match self {
            Self::Admit { .. } => "admit",
            Self::ObservedEnded { .. } => "observed_ended",
            Self::Claim { .. } => "claim",
            Self::NotSent { .. } => "not_sent",
            Self::Started { .. } => "started",
            Self::SendUnknown { .. } => "send_unknown",
            Self::Steer { .. } => "steer",
            Self::Steered { .. } => "steered",
            Self::SteerUnknown { .. } => "steer_unknown",
            Self::SteerRefused { .. } => "steer_refused",
            Self::Asked { .. } => "asked",
            Self::RunEnded { .. } => "run_ended",
            Self::CheckPassed { .. } => "check_passed",
            Self::CheckFailed { .. } => "check_failed",
            Self::Finish { .. } => "finish",
            Self::Overdue { .. } => "overdue",
            Self::OpenBlock { .. } => "open_block",
            Self::CloseBlock { .. } => "close_block",
            Self::DependencyEnded { .. } => "dependency_ended",
            Self::ClockRetry => "clock_retry",
            Self::ReleasePartHold { .. } => "release_part_hold",
            Self::Pause { .. } => "pause",
            Self::Resume { .. } => "resume",
            Self::Correct { .. } => "correct",
            Self::Retry { .. } => "retry",
            Self::Approve { .. } => "approve",
            Self::Answer { .. } => "answer",
            Self::ResolveSend { .. } => "resolve_send",
            Self::Cancel { .. } => "cancel",
        }
    }
}

fn matches(target: &str, command: &str, at: At) -> bool {
    target
        .split_once(':')
        .is_some_and(|(cmd, point)| cmd == command && point == at.as_str())
}

/// Aborts the process when `FERRYX_WORK_CRASH_AT` names `<command>:<at>` and the
/// `FERRYX_WORK_CRASH_ONCE` marker file does not exist yet (creating it first).
pub fn reached(command: &'static str, at: At) {
    if !cfg!(debug_assertions) {
        return;
    }
    let Ok(target) = std::env::var("FERRYX_WORK_CRASH_AT") else {
        return;
    };
    if !matches(&target, command, at) {
        return;
    }
    if let Some(marker) = std::env::var_os("FERRYX_WORK_CRASH_ONCE").filter(|p| !p.is_empty()) {
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&marker)
        {
            Ok(_) => {}
            Err(error) if error.kind() == ErrorKind::AlreadyExists => return,
            Err(error) => {
                eprintln!("ferryx crash point marker {marker:?} could not be created: {error}");
                return;
            }
        }
    }
    std::process::abort();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_command_and_point() {
        assert!(matches("claim:committed", "claim", At::Committed));
        assert!(matches(
            "run_ended:before-effect",
            "run_ended",
            At::BeforeEffect
        ));
        assert!(!matches("claim:committed", "claim", At::BeforeEffect));
        assert!(!matches("claim:committed", "started", At::Committed));
        assert!(!matches("claim", "claim", At::Committed));
    }

    #[test]
    fn command_name_is_snake_case() {
        assert_eq!(Command::ClockRetry.name(), "clock_retry");
        assert_eq!(
            Command::Finish {
                request_revision: 1,
            }
            .name(),
            "finish"
        );
    }
}
