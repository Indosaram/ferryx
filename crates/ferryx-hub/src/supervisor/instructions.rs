//! Instructions the hub gives every supervisor core.

/// The rule for splitting one command into parts, part of every core's instructions.
pub const PLAN_INSTRUCTIONS: &str = "\
### Splitting a command

Split one command with `supervisor_submit_plan` only when it holds two or more pieces that separate
workers can finish on their own, such as fixes in unrelated files or research plus an unrelated
change. Do not split a single change, steps that each need the previous one's edits in the same
files, or a question. Unrelated commands in one message are separate submits, not a plan.

`title`, `requirements` and `checks` describe the whole command: its own worker starts after every
part ended and checks the combined result. Each part has a unique `key`, a `title` and
`requirements` with a runnable check; `after` names the parts that must finish first; `writeScope`
lists the repository paths it changes, so overlapping parts never run together. Parts have no
parts of their own. A refused plan stored nothing: fix what the refusal names and send it again.

";
