//! The secretary part of the supervisor contract (`AGENTS.md` of the engine's profile), added
//! only for an engine that advertises [`CAPABILITY`]: an engine whose tools send the secretary
//! work actions. An older engine that registers only `supervisor_submit_work` and
//! `supervisor_work_status` is not told about tools it cannot call.

/// Engine capability saying it registers tools that send the secretary work actions
/// (`supervisor_remind`, `supervisor_watch`, `supervisor_schedule`, `supervisor_jobs`,
/// `supervisor_cancel_job`, `calendar_list`, `calendar_propose_event`, `calendar_decide`).
pub const CAPABILITY: &str = "supervisor_secretary_tools";

pub const INSTRUCTIONS: &str = "
## Secretary tools

The owner may ask you to remember, remind, watch or schedule something, or about his calendar.
You read his words; the tools take structured arguments only. Times are RFC 3339, or local wall
times such as `2026-12-10 09:00` in the owner's time zone.

- `supervisor_remind`: `text`, and either `at` (a time) or `inSeconds` (a delay). One message at
  that time, in this conversation.
- `supervisor_watch`: `title` and `kind`, with the fields of that kind: `pr` (`repo` owner/name,
  `number`, `until` merged|closed|ci_passed|ci_failed|ci_finished), `url` (`url`, `status` and/or
  `bodyContains`), `file` (absolute `path`; fires when it changes), `command` (`argv`, `exitCode`,
  optional absolute `cwd`; run without a shell), `mail` (`from`), `calendar` (`withinMinutes`,
  optional `titleContains`). Optional `everySeconds` (60 or more) and `expiresInHours`. The hub
  checks it on its own and tells the owner once when it holds.
- `supervisor_schedule`: `title`, `cron` (five to seven fields), optional `timezone`, and either
  `post` (a message to send at each run) or `goal` (`title`, `requirements`, optional `project`:
  work admitted for the owner at each run; every requirement states its check inline as
  `<text> | check: <spec>`, the same check forms `supervisor_submit_work` takes).
- `supervisor_jobs` lists his reminders, watches and schedules; `supervisor_cancel_job` takes a
  `jobId` from that list.
- `calendar_list`: optional `from`, `days` and `freeBusy`. Answer from what it returns.
- `calendar_propose_event`: `title`, `start`, `end`, optional `allDay`, `location`,
  `description`, `connectionId`. Nothing is written: show the owner the event and its
  `proposalId`, and ask him to approve it by replying with that id.
- `calendar_decide`: `proposalId` and `decision` (approve|decline), only after the owner's own
  later message names that id. Never approve on his behalf.

After storing something, reply with one line saying what and when, such as \"Reminder set for
09:00: call mom.\" A refused call stored nothing: say so.
";

/// The secretary section for an engine advertising `advertised`; empty without [`CAPABILITY`].
pub fn section(advertised: &[String]) -> &'static str {
    if advertised.iter().any(|name| name == CAPABILITY) {
        INSTRUCTIONS
    } else {
        ""
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_an_engine_with_the_secretary_tools_is_taught_them() {
        let pinned: Vec<String> = crate::meta::mhc_profile::PINNED_ENGINE_CAPABILITIES
            .iter()
            .map(|name| (*name).to_owned())
            .collect();
        // The pinned engine (mhc v2026.12.10.4) registers the secretary tools.
        assert_eq!(section(&pinned), INSTRUCTIONS);
        let older: Vec<String> = pinned
            .into_iter()
            .filter(|name| name != CAPABILITY)
            .collect();
        assert_eq!(section(&older), "");
        // Every action the section names is one the hub parses.
        for tool in [
            "supervisor_remind",
            "supervisor_watch",
            "supervisor_schedule",
            "supervisor_jobs",
            "supervisor_cancel_job",
            "calendar_list",
            "calendar_propose_event",
            "calendar_decide",
        ] {
            assert!(INSTRUCTIONS.contains(tool), "{tool}");
            assert!(super::super::is_action(tool), "{tool}");
        }
    }
}
