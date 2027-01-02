//! Positive process evidence only. Sampling frequency is not a state timeout.
use super::PtySession;
use std::collections::HashMap;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Foreground {
    /// An agent process owns the PTY. `agent` is the canonical agent name the process was
    /// recognized by (see [`agent_identity`]), so a consumer can pick that agent's discovery
    /// adapter without re-reading the process table.
    Agent {
        pid: u32,
        agent: &'static str,
    },
    Shell,
    Other,
}

/// The positive process evidence an observation carries about agent ownership of a PTY.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AgentProcessEdge {
    /// An agent process was observed where none was before: screen inference is meaningful again.
    Observed,
    /// The agent no longer owns the pane: the shell owns the foreground again, or a program that
    /// is no agent has held it for consecutive listings. The agent's work is over.
    Released,
    /// A different agent took the pane without the shell prompting in between (`claude` quit and
    /// `codex` ran from the same command line, an agent `exec`ed another, a suspended agent was
    /// resumed over a running one). The previous agent's work is over AND a new agent is running,
    /// so a consumer applies a release followed by a sighting.
    Replaced,
}

/// How many consecutive listings must show a non-agent, non-shell foreground before the agent
/// that held the pane counts as gone. One listing is not enough: `omo && ls` runs `ls` for a
/// moment between the agent's exit and the prompt, and a listing taken while the agent hands the
/// terminal to a short-lived child must not end it. Two listings are at least one marker change
/// or one idle refresh apart, so a program that keeps the terminal (`npm run dev`, `vim`, a second
/// REPL) is released within a couple of seconds instead of never.
const OTHER_RELEASE_LISTINGS: u8 = 2;

/// How many successive listings one process whose arguments cannot be read keeps the answer
/// unknown. An exec is over by the next listing; a process that stays unreadable (another
/// user's) must not hold an agent that quit. The foreground observer asks for as many
/// follow-up listings after an unknown answer, so an idle pane gets the final one too.
pub const UNREAD_LISTINGS: u8 = 2;

#[derive(Default)]
pub struct ProcessTransition {
    /// The canonical agent observed since the last release, `None` once no agent owns the pane.
    agent: Option<&'static str>,
    /// Consecutive listings that showed a non-agent, non-shell foreground while an agent was held.
    other_streak: u8,
    /// An agent the daemon before this one knew and no listing here has shown yet.
    handed_over: bool,
}

/// Whether two process-derived agent names are the same program for tracking purposes.
///
/// `omo` and `maho` are the same `mhc` family across the binary split (a reloaded pane is
/// relabelled between them by the server's own reconciliation), and every launcher alias resolves
/// to its registry id (`cursor-agent` and `agent` are both `cursor`).
pub fn same_agent_family(left: &str, right: &str) -> bool {
    let canonical = |name: &str| -> String {
        let name = name.trim();
        let id = ferryx_agent_detect::registry::resolve(name)
            .map(|spec| spec.id)
            .unwrap_or(name);
        match id.to_ascii_lowercase().as_str() {
            "maho" | "omo" => "mhc-family".to_string(),
            other => other.to_string(),
        }
    };
    canonical(left) == canonical(right)
}

/// The id an agent name is published under: the registry's canonical id for a known launcher name.
pub fn published_agent_id(name: &str) -> String {
    let name = name.trim();
    ferryx_agent_detect::registry::resolve(name)
        .map(|spec| spec.id.to_string())
        .unwrap_or_else(|| name.to_ascii_lowercase())
}

impl ProcessTransition {
    /// A pane whose agent another daemon knew before this one lists the pane for the first time:
    /// when its shell is in front by then, the exit is still an edge. Another program in front
    /// says nothing of an agent no listing has shown: it may run inside that program (tmux).
    pub fn handed_over(agent: &str) -> Self {
        Self {
            handed_over: ferryx_agent_detect::registry::resolve(agent).is_some(),
            ..Self::default()
        }
    }

    /// Whether a listing showed an agent in the pane and none since then showed that it left.
    pub fn holds_agent(&self) -> bool {
        self.agent.is_some()
    }

    pub fn observe(&mut self, current: Option<Foreground>) -> Option<AgentProcessEdge> {
        // Unknown ownership is not evidence in either direction.
        let current = current?;
        match current {
            Foreground::Agent { agent, .. } => {
                self.other_streak = 0;
                self.handed_over = false;
                match self.agent.replace(agent) {
                    None => Some(AgentProcessEdge::Observed),
                    // The same program family still owns the pane (a restarted `claude` from the
                    // same command line is still `claude`; its new conversation is discovery's
                    // business, not an identity change).
                    Some(previous) if same_agent_family(previous, agent) => {
                        self.agent = Some(previous);
                        None
                    }
                    Some(_) => Some(AgentProcessEdge::Replaced),
                }
            }
            // An agent rarely hands the terminal straight back to the prompt: it exits, the shell
            // runs whatever came next in the command line, and only then prompts. Releasing only
            // on an immediate agent -> shell edge therefore misses real exits and pins the pane
            // to its last activity forever. The shell owning the foreground is the evidence.
            Foreground::Shell if self.agent.is_some() || self.handed_over => {
                self.agent = None;
                self.other_streak = 0;
                self.handed_over = false;
                Some(AgentProcessEdge::Released)
            }
            // A non-agent, non-shell foreground while no agent is a child of the shell nor in the
            // foreground group (classification would have returned the agent otherwise, suspended
            // or not) means the agent is gone and another program took the pane. It is held for
            // consecutive listings first, because the gap between an agent's exit and the next
            // command of the same line is exactly one such listing.
            Foreground::Other if self.agent.is_some() => {
                self.other_streak = self.other_streak.saturating_add(1);
                if self.other_streak >= OTHER_RELEASE_LISTINGS {
                    self.agent = None;
                    self.other_streak = 0;
                    Some(AgentProcessEdge::Released)
                } else {
                    None
                }
            }
            Foreground::Shell | Foreground::Other => None,
        }
    }
}

/// Tracks whether any program other than the shell held the terminal, so its exit can reset
/// the input modes it may have left behind.
///
/// A full-screen program enables terminal input modes to read keys precisely -- the kitty
/// keyboard protocol (`CSI > u`) and xterm `modifyOtherKeys` (`CSI > 4 ; 2 m`) -- and disables
/// them again on its own way out. A program killed with a signal that cannot be handled never
/// runs that teardown, so the modes stay enabled in the terminal that owns the state. Arrow keys
/// are then encoded in the program's format, which a shell prompt cannot parse and prints as
/// literal characters. The shell owning the foreground again is the evidence that this program
/// is gone.
///
/// Bracketed paste (`CSI ? 2004`) is deliberately not part of this: every interactive shell
/// re-enables it at each prompt (measured for zsh), so it heals on its own, and clearing it
/// after the shell already announced it would leave the shell believing paste is guarded while
/// a multi-line paste executes line by line.
#[derive(Default)]
pub struct KeyboardModeTransition {
    /// A program other than the shell has owned the foreground since the last shell sample.
    program_observed: bool,
}

/// The sequences that restore the two input modes a killed program cannot restore itself.
///
/// Each one is the documented "off" for a mode a full-screen program turns on:
/// - `CSI < 8 u` pops every entry of the kitty keyboard protocol stack. The 8 is the stack
///   depth, so a pop that large resets it instead of unwinding one level, which is what a
///   dead program's leftover push needs.
/// - `CSI > 4 ; 0 m` is xterm `modifyOtherKeys` reset.
///
/// These are mode changes, not output: feeding them to the terminal's own state changes how
/// later keys are encoded without drawing anything or disturbing scrollback. A full reset
/// (`ESC c`) is deliberately not used here because it would erase the screen the user is
/// still reading.
pub const KEYBOARD_MODE_RESET: &[u8] = b"\x1b[<8u\x1b[>4;0m";

/// The positive evidence that a program which may have changed input modes has exited.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyboardModeEdge {
    /// A program held the terminal and the shell owns it again now.
    ProgramExited,
}

impl KeyboardModeTransition {
    /// Starting state for a session adopted across a daemon handover: a program may have held
    /// the terminal before the handover and exited while the predecessor's hub was frozen, so
    /// the first shell sample on the successor restores the keyboard modes once.
    pub fn adopted() -> Self {
        Self {
            program_observed: true,
        }
    }

    /// A sample of the pane's foreground ownership.
    ///
    /// Only a program that held the terminal can have changed these modes, and only the shell
    /// owning the foreground again proves it stopped holding them. A suspended program (Ctrl-Z)
    /// is treated like a running one on purpose: it is still alive with the pane as its
    /// controlling terminal and still expects its own encoding when resumed. `shell_alone` is
    /// not consulted because a leftover background child keeps it false for the rest of the
    /// pane's life, which would suppress the restore exactly when it is most needed.
    pub fn observe(&mut self, current: Option<Foreground>) -> Option<KeyboardModeEdge> {
        // Unknown ownership is not evidence in either direction.
        let current = current?;
        match current {
            Foreground::Shell => {
                let had_program = self.program_observed;
                self.program_observed = false;
                had_program.then_some(KeyboardModeEdge::ProgramExited)
            }
            // Agents and unclassified programs alike can leave the modes enabled.
            Foreground::Agent { .. } | Foreground::Other => {
                self.program_observed = true;
                None
            }
        }
    }

    /// Records `current` and, when a program-exit edge fires, consumes it only if `publish`
    /// returns `true`. When `publish` returns `false` (for example because a concurrent
    /// handover export froze the hub), `program_observed` remains set so the next shell sample
    /// after an abort retries the reset.
    pub fn observe_and_publish(
        &mut self,
        current: Option<Foreground>,
        publish: impl FnOnce(KeyboardModeEdge) -> bool,
    ) -> bool {
        let Some(edge) = self.observe(current) else {
            return false;
        };
        if publish(edge) {
            true
        } else {
            self.program_observed = true;
            false
        }
    }
}

/// One session's classification against a tick's process listing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Observation {
    pub foreground: Foreground,
    /// The shell owns the foreground and the listing shows no other process that may belong to
    /// the pane: on Unix no child of the shell, no other member of the foreground group and no
    /// other process whose controlling terminal is the pane's; on Windows no descendant and no
    /// process orphaned since the shell started that may have come from this pane (see the
    /// Windows `Lineage`). Any program other than the shell that wrote to the pane before the
    /// listing was taken has exited.
    pub shell_alone: bool,
}

/// Per session, whether the newest OSC 7501 summary change is a transient record (`working`,
/// `blocked` or `idle`) whose program has not been seen gone yet, and the foreground process
/// group it was reported from.
///
/// [`ProcessTransition`] releases only after it has sampled an agent, and a reporting program can
/// live shorter than one observation tick, or be no agent at all. Its records then outlive it and
/// pin the pane to its last report. Two kinds of positive process evidence end a report instead:
///
/// - the shell owns the foreground from a group other than the one the report came from;
/// - a process listing requested after the report was applied shows the shell alone
///   ([`Observation::shell_alone`]), so no program other than the shell that could have written
///   it is still running.
///
/// The second covers ConPTY, which has no process group at all. A lone shell is no evidence
/// against the shell itself, so it does not release a report published while the shell's own
/// group held the foreground (or whose group could not be read) on its own: that may be a builtin
/// or a sourced function (a `read` prompt that reported `blocked`). A reporter that exited before
/// its bytes were parsed is attributed to the shell's group the same way; what tells it apart is
/// the foreground the observer sampled last ([`Self::sampled`], every pass that reads a pane's
/// marker: while the pane is active, and at each listing) before the
/// report. When that sample was a group other than the report's own and other than the shell's
/// (learned from the observer's Shell observations), a child held the terminal and has handed it
/// back since: the report is taken to be that child's, and a later lone-shell listing (which
/// proves every child and every other foreground-group member gone) releases it. Each report also
/// counts as a sample of its own group, so only the first report after the hand-back carries it.
///
/// The trade-off: a report the shell itself writes after a sampled child exited, before the next
/// tick samples the shell's group again, is released by the next lone-shell listing although its
/// writer is alive. An interactive `child; printf ...` (a function or alias that runs a sampled
/// child and then reports `blocked` before a `read`) almost always lands there, so its transient
/// status is cleared while the shell waits; done and error records are never dropped this way,
/// and a script's own lines report from the script's group, not the shell's. A report from the
/// shell with no other group sampled
/// since the previous sample or report is never released this way, nor is one before the shell's
/// group has been learned. A reporter that lived shorter than one tick and was never sampled
/// stays, as do the shell's own reports, until a prompt start, a clear or a newer report.
/// Neither path ever releases on elapsed time or on unknown ownership.
#[derive(Default)]
pub struct ProtocolReporters {
    reports: parking_lot::Mutex<HashMap<String, Report>>,
    /// Per session, the foreground groups the observer has seen. Locked after `reports` when
    /// both are held.
    groups: parking_lot::Mutex<HashMap<String, SeenGroups>>,
}

/// One session's newest applied summary change.
struct Report {
    revision: u64,
    /// The change was transient and no release has consumed it yet.
    pending: bool,
    /// The foreground group the transient change was reported from, when known (Unix only).
    group: Option<u32>,
    /// The last foreground sampled before the report was a group other than the report's and
    /// the shell's: the report most likely came from that child, which has handed back since.
    departed: bool,
}

/// One session's foreground group evidence (Unix only).
#[derive(Default)]
struct SeenGroups {
    /// The newest known foreground group, from an observer sample or a report.
    last: Option<u32>,
    /// The group the shell owned the foreground from when last observed as Shell.
    shell: Option<u32>,
}

impl ProtocolReporters {
    /// The observer sampled the session's foreground `group`. Unknown (`None`) keeps the last
    /// known group.
    pub fn sampled(&self, session_id: &str, group: Option<u32>) {
        if let Some(group) = group {
            self.groups
                .lock()
                .entry(session_id.to_string())
                .or_default()
                .last = Some(group);
        }
    }

    /// A session's summary changed. A transient summary stays pending until its program is seen
    /// gone and remembers the foreground `group` it was reported from; anything else (`done`,
    /// `error`, a clear) leaves nothing to release.
    ///
    /// Changes are published outside the mirror lock and may arrive out of order; one whose
    /// `revision` is not newer than the last applied is ignored, so a stale clear cannot erase
    /// the group of a newer transient report (nor a stale report revive a cleared one).
    pub fn reported(&self, session_id: &str, revision: u64, transient: bool, group: Option<u32>) {
        let mut reports = self.reports.lock();
        if reports
            .get(session_id)
            .is_some_and(|report| report.revision >= revision)
        {
            return;
        }
        let mut groups = self.groups.lock();
        let seen = groups.entry(session_id.to_string()).or_default();
        let departed = match (seen.last, seen.shell) {
            (Some(last), Some(shell)) => transient && Some(last) != group && last != shell,
            _ => false,
        };
        if group.is_some() {
            seen.last = group;
        }
        reports.insert(
            session_id.to_string(),
            Report {
                revision,
                pending: transient,
                group: group.filter(|_| transient),
                departed,
            },
        );
    }

    /// A feed applied a transient record under `revision` from the foreground `group`, whether
    /// or not it changed the summary. A record that changed no summary (a repeated report, or
    /// one hidden behind the root record) never reaches [`Self::reported`], yet an exit decision
    /// gathered before it was applied keeps it; it stays pending under its own revision so a
    /// later observation that proves its program gone releases it. Delivered before the same
    /// feed's summary change, which carries the same revision and is then ignored.
    pub fn transient_applied(&self, session_id: &str, revision: u64, group: Option<u32>) {
        self.reported(session_id, revision, true, group);
    }

    /// The revision of the session's newest applied change, 0 before any. The observer reads it
    /// before it requests a process listing and hands it back with that listing's evidence.
    pub fn newest(&self, session_id: &str) -> u64 {
        self.reports
            .lock()
            .get(session_id)
            .map_or(0, |report| report.revision)
    }

    /// Whether `current`, observed while `group` owned the foreground, proves the program behind
    /// the pending report gone. `Some` once per report, carrying the newest revision whose
    /// records that evidence covers: the mirror release drops only records applied by then, so a
    /// report parsed after the decision (or one that never reached this map because it did not
    /// change the summary) survives it.
    ///
    /// `alone_after` is `Some(newest)` when the same listing showed the shell alone and was
    /// requested while `newest` (see [`Self::newest`]) was the session's newest revision. Only a
    /// report applied by then was written by a process that existed before the listing, so only
    /// such a report is released by it; a report applied later may come from a program the
    /// listing never saw.
    ///
    /// `live_group` re-reads the foreground group under the same lock a report takes: a program
    /// that started and reported after `current` was observed owns the foreground now, so its
    /// fresh report is never mistaken for one the shell already took back. ConPTY has no group,
    /// so there both sides are `None` and the revision bound is the guard.
    pub fn foreground_returned(
        &self,
        session_id: &str,
        current: Option<Foreground>,
        group: Option<u32>,
        alone_after: Option<u64>,
        live_group: impl FnOnce() -> Option<u32>,
    ) -> Option<u64> {
        if current != Some(Foreground::Shell) {
            return None;
        }
        if let Some(group) = group {
            self.groups
                .lock()
                .entry(session_id.to_string())
                .or_default()
                .shell = Some(group);
        }
        let mut reports = self.reports.lock();
        let report = reports
            .get_mut(session_id)
            .filter(|report| report.pending)?;
        let left_group = group.is_some_and(|group| report.group.is_some_and(|from| from != group));
        // Whether the report's writer can be told apart from the shell: with process groups only
        // a report from another group, or one that followed a child's hand-back, can; ConPTY has
        // no group to attribute it by.
        let not_the_shell = match (report.group, group) {
            _ if report.departed => true,
            (Some(from), Some(now)) => from != now,
            (None, Some(_)) => false,
            (_, None) => true,
        };
        // A lone-shell listing covers every record applied before it was requested; the group
        // edge covers the report it judged.
        let alone_through =
            alone_after.filter(|newest| not_the_shell && report.revision <= *newest);
        if (left_group || alone_through.is_some()) && live_group() == group {
            // Keep the revision: an older change still in flight must not re-install the group.
            report.pending = false;
            report.group = None;
            report.departed = false;
            return Some(
                alone_through.map_or(report.revision, |newest| newest.max(report.revision)),
            );
        }
        None
    }

    /// Keeps only the sessions `live` accepts.
    pub fn retain(&self, live: impl Fn(&str) -> bool) {
        self.reports.lock().retain(|id, _| live(id));
        self.groups.lock().retain(|id, _| live(id));
    }
}

/// Splits a command line into tokens, honoring double quotes.
///
/// A Windows command line is quote-delimited whenever a path contains a space, and
/// `split_whitespace` then hands back fragments (`"C:\Program`, `Files\nodejs\node.exe"`)
/// that name neither an interpreter nor an agent. Backslashes are path separators here,
/// never escapes, so only the quote character is special.
fn command_tokens(command: &str) -> Vec<&str> {
    let mut tokens = Vec::new();
    let mut start = None;
    let mut quoted = false;
    for (index, character) in command.char_indices() {
        match character {
            '"' => {
                quoted = !quoted;
                if start.is_none() {
                    start = Some(index);
                }
            }
            ' ' | '\t' if !quoted => {
                if let Some(begin) = start.take() {
                    tokens.push(&command[begin..index]);
                }
            }
            _ => {
                if start.is_none() {
                    start = Some(index);
                }
            }
        }
    }
    if let Some(begin) = start {
        tokens.push(&command[begin..]);
    }
    tokens
}

/// Strips a trailing `suffix` whatever its casing, still returning a slice of the input.
///
/// Windows command lines and `Win32_Process.Name` values carry whatever casing the install
/// used (`Claude.EXE`), so a case-sensitive strip leaves the suffix on the name and the name
/// lists below stop matching. No allocation, so this stays free on the per-tick path.
fn strip_suffix_ignore_ascii_case<'a>(value: &'a str, suffix: &str) -> &'a str {
    let mut value = value;
    while let Some(start) = value.len().checked_sub(suffix.len()) {
        match value.get(start..) {
            Some(tail) if tail.eq_ignore_ascii_case(suffix) => value = &value[..start],
            _ => break,
        }
    }
    value
}

/// Membership in a literal name list, compared without regard to case. The interpreter list
/// and the agent list both go through here, so the rule lives in one place.
fn is_named(name: &str, known: &[&str]) -> bool {
    known
        .iter()
        .any(|candidate| name.eq_ignore_ascii_case(candidate))
}

/// The final name component of a token: surrounding quotes, either path separator and a
/// trailing `.exe` in any casing all normalize away.
fn executable_name(token: &str) -> &str {
    let name = token
        .trim_matches('"')
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or("");
    strip_suffix_ignore_ascii_case(name, ".exe")
}

/// The name an agent is recognized by: [`executable_name`] plus an interpreter's `.js`
/// entry point, again in any casing.
fn agent_name(token: &str) -> &str {
    strip_suffix_ignore_ascii_case(executable_name(token), ".js")
}

/// The trailing whitespace-delimited segment of a command line: where an interpreter's entry
/// point still sits when the argument list itself left no token behind.
fn last_segment(command: &str) -> Option<&str> {
    command.rsplit([' ', '\t']).next()
}

/// Interpreters whose entry point, not the binary itself, names the agent.
const INTERPRETERS: [&str; 6] = ["node", "bun", "python", "python3", "sh", "bash"];

/// A listed interpreter, or a versioned CPython binary (`python3.12`) that a console-script
/// shebang such as aider's resolves to.
fn is_interpreter(name: &str) -> bool {
    is_named(name, &INTERPRETERS)
        || (name.len() > 8
            && name
                .get(..8)
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case("python3."))
            && name[8..].bytes().all(|byte| byte.is_ascii_digit()))
}

/// Interpreter flags whose argument is inline code, not an entry point: what follows them
/// (`sh -c omo`) is never the script that names the agent.
const INLINE_CODE_FLAGS: [&str; 3] = ["-c", "-e", "--eval"];

/// Entry-point basenames too generic to name an agent on their own (`dist/bundle/cli.js`).
const GENERIC_ENTRY_POINTS: [&str; 3] = ["cli", "index", "main"];

/// The agent a generic entry point belongs to: the first package directory that appears as
/// whole path segments anywhere in the argument list, with either path separator.
fn package_agent(tokens: &[&str]) -> Option<&'static str> {
    package_agents().iter().find_map(|&(package, agent)| {
        let expected: Vec<&str> = package.split('/').collect();
        tokens
            .iter()
            .any(|token| {
                let segments: Vec<&str> = token.trim_matches('"').split(['/', '\\']).collect();
                segments.windows(expected.len()).any(|window| {
                    window
                        .iter()
                        .zip(&expected)
                        .all(|(segment, wanted)| segment.eq_ignore_ascii_case(wanted))
                })
            })
            .then_some(agent)
    })
}

/// Package directories that identify the agent behind a generic entry point, in table order:
/// omo runs the senpi bundle with an `omo-ai` extension, so `omo-ai` must come before senpi.
fn package_agents() -> Vec<(&'static str, &'static str)> {
    ferryx_agent_detect::registry::AGENTS
        .iter()
        .flat_map(|spec| {
            spec.package_names
                .iter()
                .map(move |package| (*package, spec.id))
        })
        .collect()
}

/// Agent executable or entry-point names, lowercase because the comparison ignores case. The
/// registry is the single source: a new agent appears in pane detection by being added there.
fn agent_names() -> Vec<&'static str> {
    // Only `command_names`: an `argv_only_names` entry is a binary the agent's CLI shares with an
    // unrelated program (cursor's editor), so a pane running it is not this agent.
    ferryx_agent_detect::registry::AGENTS
        .iter()
        .flat_map(|spec| spec.command_names.iter().copied())
        .collect()
}

/// The agent name a launcher binary is recognized by, mapped to the agent id the rest of Ferryx
/// uses (discovery, resume, machine admission). cursor's binary is `agent` or `cursor-agent`,
/// and antigravity's is `agy`.
fn canonical_agent_name(matched: &'static str) -> &'static str {
    match matched {
        "agent" => "cursor-agent",
        other => ferryx_agent_detect::registry::resolve(other)
            .map(|spec| spec.id)
            .unwrap_or(other),
    }
}

#[cfg(test)]
fn is_agent(command: &str) -> bool {
    agent_identity(command).is_some()
}

/// Which agent `command` launches, by its executable or interpreter entry point.
pub fn agent_identity(command: &str) -> Option<&'static str> {
    let tokens = command_tokens(command);
    let program = tokens.first().copied()?;
    let candidate = if is_interpreter(executable_name(program)) {
        // Interpreter entry points, not arbitrary arguments such as `echo omo`. The script is
        // the first argument after the interpreter's own flags (`node --no-warnings=X agent`);
        // a command line that carries none still ends in its entry point, so the last path
        // segment of the line is the fallback.
        let mut arguments = tokens.iter().skip(1).copied();
        let script = loop {
            match arguments.next() {
                Some(flag) if is_named(flag, &INLINE_CODE_FLAGS) => return None,
                Some(flag) if flag.starts_with('-') => continue,
                other => break other,
            }
        };
        let script = script.or_else(|| last_segment(command)).unwrap_or("");
        if is_named(agent_name(script), &GENERIC_ENTRY_POINTS) {
            // A bundled CLI (`senpi/dist/bundle/cli.js`) is named by its package, not its file.
            return package_agent(&tokens);
        }
        script
    } else {
        program
    };
    let name = agent_name(candidate);
    agent_names()
        .iter()
        .copied()
        .find(|known| name.eq_ignore_ascii_case(known))
        .map(canonical_agent_name)
}

fn is_shell(command: &str) -> bool {
    let name = command
        .split_whitespace()
        .next()
        .unwrap_or("")
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or("")
        .trim_start_matches('-');
    matches!(
        name.trim_end_matches(".exe"),
        "sh" | "bash"
            | "zsh"
            | "fish"
            | "dash"
            | "ksh"
            | "tcsh"
            | "csh"
            | "pwsh"
            | "powershell"
            | "cmd"
            | "nu"
    )
}

/// Which of a pane's agent processes names the pane.
///
/// `agents` holds `(pid, parent, in_foreground_group, name)` in listing order, and `parent_of`
/// answers the parent of any listed pid. An agent that descends from another candidate (through
/// any number of intermediate processes: `omo` -> `sh` -> `codex`) is that agent's helper or
/// hosted child and never names the pane while its ancestor lives; picking by listing order let
/// the name flap between an engine and the agent it hosts. Among the outermost agents, the one
/// holding the terminal wins over one suspended in the background (`claude` stopped with Ctrl-Z
/// while `codex` runs), then listing order decides.
#[cfg_attr(not(unix), allow(dead_code))]
fn pick_agent(
    agents: &[(Option<u32>, Option<u32>, bool, &'static str)],
    parent_of: impl Fn(u32) -> Option<u32>,
) -> Option<(Option<u32>, &'static str)> {
    let candidates: std::collections::HashSet<u32> =
        agents.iter().filter_map(|agent| agent.0).collect();
    let descends_from_candidate = |agent: &(Option<u32>, Option<u32>, bool, &'static str)| {
        let mut next = agent.1;
        // Bounded: a listing taken mid-fork can briefly show a cycle.
        for _ in 0..64 {
            let Some(pid) = next.filter(|pid| *pid > 1) else {
                return false;
            };
            if candidates.contains(&pid) && Some(pid) != agent.0 {
                return true;
            }
            next = parent_of(pid);
        }
        false
    };
    let outermost: Vec<_> = agents
        .iter()
        .filter(|agent| !descends_from_candidate(agent))
        .collect();
    let pool = if outermost.is_empty() {
        agents.iter().collect()
    } else {
        outermost
    };
    pool.iter()
        .find(|agent| agent.2)
        .or_else(|| pool.first())
        .map(|agent| (agent.0, agent.3))
}

#[cfg(any(unix, windows))]
pub mod tree;

#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
use self::macos as listing;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
use self::linux as listing;
#[cfg(windows)]
mod windows;
#[cfg(windows)]
use self::windows as listing;

/// Unix targets without a native listing backend: ownership stays unknown there.
#[cfg(all(unix, not(any(target_os = "macos", target_os = "linux"))))]
mod listing {
    pub(super) fn sample() -> std::io::Result<Vec<super::Process>> {
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "no process listing on this platform",
        ))
    }

    pub(super) fn command_line(_: u32) -> Option<String> {
        None
    }

    pub(super) fn row(_: u32) -> Option<super::Process> {
        None
    }

    pub(super) fn pane_tty(_: &std::path::Path) -> Option<u64> {
        None
    }
}

/// One row of a Unix process listing, read from the kernel without forking.
#[cfg(unix)]
struct Process {
    pid: Option<u32>,
    parent: Option<u32>,
    pgid: Option<u32>,
    /// The controlling terminal's device number; `None` for no terminal.
    tty: Option<u64>,
    /// The kernel's short command name, the command line's stand-in when that is unreadable.
    name: String,
    /// When the process started, in the backend's own unit; with the pid it names one process.
    started: Option<u64>,
    /// Exited and not reaped yet: listed by name, but it runs nothing.
    exited: bool,
    /// The full command line, read on first use: a classification only inspects the rows in
    /// the pane's foreground group or under its shell.
    command: std::sync::OnceLock<String>,
}

#[cfg(unix)]
impl Process {
    /// The command line, read after the listing. It is kept only when the pid, read again once
    /// the command line is in hand, is still the process the listing showed: same start time
    /// (not a reused pid) and same name (no exec since). Otherwise the row would pair the
    /// listing's group and name with another program's arguments, so it falls back to its name.
    fn command(&self) -> &str {
        self.command.get_or_init(|| {
            self.pid
                .and_then(|pid| {
                    let command = listing::command_line(pid)?;
                    listing::row(pid)
                        .filter(|now| now.started == self.started && now.name == self.name)?;
                    Some(command)
                })
                .unwrap_or_else(|| self.name.clone())
        })
    }

    /// Whether [`Self::command`] is only the name standing in for arguments that may name an
    /// agent: an interpreter read in the middle of its exec, or one that changed while it was
    /// read. An interpreter that really runs without arguments still reads as its name.
    fn may_hide_an_agent(&self) -> bool {
        !self.exited
            && self.command() == self.name
            && match self.pid.and_then(listing::command_line) {
                Some(now) => now != self.name,
                None => is_interpreter(&self.name),
            }
    }
}

/// One row of the Windows process table.
#[cfg(windows)]
#[derive(Clone)]
struct Process {
    pid: u32,
    parent: u32,
    /// The image name (`pwsh.exe`).
    name: String,
    /// The command line, read on first use: only the shell's descendants are inspected.
    command: std::sync::OnceLock<Option<String>>,
    /// The Windows logon session; a process in another one cannot have the pane's console.
    session: Option<u32>,
    /// Creation time as a UTC FILETIME, `None` when unknown.
    created: Option<i64>,
}

#[cfg(windows)]
impl Process {
    fn command(&self) -> Option<&str> {
        self.command
            .get_or_init(|| listing::command_line(self.pid, self.created))
            .as_deref()
    }
}

/// One process listing shared by every session an observer pass classifies.
///
/// The listing is read from the kernel (`sysctl(KERN_PROC_ALL)` on macOS, `/proc` on Linux,
/// `NtQuerySystemInformation` on Windows), never by forking `ps` or `powershell.exe`. It is
/// still a walk of the whole process table, so a pass captures it once and hands the same
/// snapshot to every [`observe_with_snapshot`] call.
pub struct ProcessSnapshot {
    /// Each Unix session filters it by its own foreground process group; a ConPTY session walks
    /// its shell's descendants.
    #[cfg(any(unix, windows))]
    processes: Vec<Process>,
    /// The rows by the fields a Unix classification selects on, built once per listing.
    #[cfg(unix)]
    index: ListingIndex,
}

/// One listing's row indices by foreground group, parent and controlling terminal. A pane only
/// looks at the rows in its group, under its shell or on its terminal, so with the index each
/// pane visits those rows instead of walking the whole process table once per pane.
#[cfg(unix)]
struct ListingIndex {
    by_group: HashMap<u32, Vec<usize>>,
    by_parent: HashMap<u32, Vec<usize>>,
    by_tty: HashMap<u64, Vec<usize>>,
    /// pid to parent for the agent ancestry walk, built on first use.
    parents: std::sync::OnceLock<HashMap<u32, u32>>,
}

#[cfg(unix)]
impl ListingIndex {
    fn new(processes: &[Process]) -> Self {
        let mut index = Self {
            by_group: HashMap::new(),
            by_parent: HashMap::new(),
            by_tty: HashMap::new(),
            parents: std::sync::OnceLock::new(),
        };
        for (row, process) in processes.iter().enumerate() {
            if let Some(group) = process.pgid {
                index.by_group.entry(group).or_default().push(row);
            }
            if let Some(parent) = process.parent {
                index.by_parent.entry(parent).or_default().push(row);
            }
            if let Some(tty) = process.tty {
                index.by_tty.entry(tty).or_default().push(row);
            }
        }
        index
    }

    /// The rows in `group`, under `shell` or on `tty`, each once and in listing order.
    fn pane_rows(&self, shell: u32, group: u32, tty: Option<u64>) -> Vec<usize> {
        let mut rows: Vec<usize> = [
            self.by_group.get(&group),
            self.by_parent.get(&shell),
            tty.and_then(|tty| self.by_tty.get(&tty)),
        ]
        .into_iter()
        .flatten()
        .flatten()
        .copied()
        .collect();
        rows.sort_unstable();
        rows.dedup();
        rows
    }

    fn parents(&self, processes: &[Process]) -> &HashMap<u32, u32> {
        self.parents.get_or_init(|| {
            processes
                .iter()
                .filter_map(|process| Some((process.pid?, process.parent?)))
                .collect()
        })
    }
}

#[cfg(unix)]
impl ProcessSnapshot {
    /// The processes of `agent`'s family in the session `leader` started. Every pane child leads a
    /// session of its own, which its foreground and background jobs stay in after it is gone.
    pub fn agents_in_session<'a>(
        &'a self,
        leader: u32,
        agent: &'a str,
    ) -> impl Iterator<Item = u32> + 'a {
        self.processes.iter().filter_map(move |process| {
            let pid = process
                .pid
                .filter(|pid| *pid != leader && !process.exited)?;
            // SAFETY: getsid takes a plain pid and only reads kernel state.
            let session = unsafe { libc::getsid(pid as libc::pid_t) };
            (session == leader as libc::pid_t && runs_agent(process.command(), agent))
                .then_some(pid)
        })
    }
}

#[cfg(windows)]
impl ProcessSnapshot {
    /// The living `agent` behind `pid`: that process itself, or, when it is a shell, an agent
    /// still running under it.
    pub fn living(&self, pid: u32, agent: &str) -> Option<u32> {
        let rows: Vec<Listed> = self
            .processes
            .iter()
            .map(|process| {
                (
                    process.pid,
                    process.parent,
                    process.created,
                    process.name.as_str(),
                )
            })
            .collect();
        let command = |pid: u32| {
            let process = self.processes.iter().find(|process| process.pid == pid)?;
            process.command().map(str::to_owned)
        };
        living_in(&rows, pid, agent, command, listing::has_exited)
    }

    /// The start time of `pid` in the unit of `process_start_time`, read without opening it.
    pub fn start_time(&self, pid: u32) -> Option<u64> {
        let process = self.processes.iter().find(|process| process.pid == pid)?;
        u64::try_from(process.created?).ok()
    }

    /// The living agent of a command line that resumes `conversation`.
    pub fn resuming(&self, agent: &str, conversation: &str) -> Option<u32> {
        self.processes
            .iter()
            .filter(|process| {
                process
                    .command()
                    .is_some_and(|command| names_conversation(command, agent, conversation))
            })
            .find_map(|process| {
                let found = self.living(process.pid, agent)?;
                let row = self.processes.iter().find(|row| row.pid == found)?;
                is_agent_process(&row.name, row.command(), agent).then_some(found)
            })
    }
}

/// Whether the program itself is `agent`, not one that merely mentions it (an editor showing
/// its transcript).
#[cfg(any(windows, test))]
fn is_agent_process(name: &str, command: Option<&str>, agent: &str) -> bool {
    !is_shell(name)
        && agent_identity(name)
            .or_else(|| command.and_then(agent_identity))
            .is_some_and(|found| same_agent_family(found, agent))
}

/// `(pid, parent, creation time, image name)` of one listed process.
#[cfg(any(windows, test))]
type Listed<'a> = (u32, u32, Option<i64>, &'a str);

/// `exited` is asked only about a process that would be the answer: one that ended after it was
/// listed runs nothing, but what it started may.
#[cfg(any(windows, test))]
fn living_in(
    rows: &[Listed<'_>],
    pid: u32,
    agent: &str,
    command: impl Fn(u32) -> Option<String>,
    exited: impl Fn(u32) -> bool,
) -> Option<u32> {
    let root = rows.iter().find(|row| row.0 == pid)?;
    if !is_shell(root.3) && !exited(pid) {
        return Some(pid);
    }
    let mut tree = vec![(pid, root.2)];
    let mut next = 0;
    while let Some(&(parent, born)) = tree.get(next) {
        next += 1;
        for &(child, of, created, name) in rows {
            // A reused parent pid is not this parent: a child is never older.
            let older = born.zip(created).is_some_and(|(born, own)| own < born);
            if of != parent || older || tree.iter().any(|(seen, _)| *seen == child) {
                continue;
            }
            tree.push((child, created));
            if is_shell(name) || is_named(executable_name(name), &["conhost", "OpenConsole"]) {
                continue;
            }
            // A child whose command line cannot be read may be the agent.
            let line = command(child);
            let blocks = line.is_none() || is_agent_process(name, line.as_deref(), agent);
            if blocks && !exited(child) {
                return Some(child);
            }
        }
    }
    None
}

#[cfg(any(windows, test))]
fn names_conversation(command: &str, agent: &str, conversation: &str) -> bool {
    !conversation.is_empty()
        && command.contains(conversation)
        && command.to_ascii_lowercase().contains(agent)
}

/// The command line of one process, where it can be read.
pub fn process_command(pid: u32) -> Option<String> {
    #[cfg(unix)]
    {
        listing::command_line(pid)
    }
    #[cfg(windows)]
    {
        listing::command_line(pid, None)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = pid;
        None
    }
}

/// Whether `pid` is known to run nothing any more; one this user may not query counts as running.
#[cfg(windows)]
pub fn process_exited(pid: u32) -> bool {
    listing::has_exited(pid)
}

pub fn runs_agent(command: &str, agent: &str) -> bool {
    agent_identity(command).is_some_and(|found| same_agent_family(found, agent))
}

/// Whether `command` is an interactive shell or a shell wrapper.
pub fn is_shell_command(command: &str) -> bool {
    command_tokens(command).first().is_some_and(|program| {
        matches!(
            executable_name(program).trim_start_matches('-'),
            "sh" | "bash" | "zsh" | "fish" | "dash" | "ksh" | "tcsh" | "csh" | "nu"
        )
    })
}

/// Capture the process listing one tick's observations share.
///
/// A failed capture is unknown ownership for every session in that tick: report no
/// foreground evidence rather than an absent agent.
pub fn capture_process_snapshot() -> std::io::Result<ProcessSnapshot> {
    #[cfg(any(unix, windows))]
    {
        let processes = listing::sample()?;
        Ok(ProcessSnapshot {
            #[cfg(unix)]
            index: ListingIndex::new(&processes),
            processes,
        })
    }
    #[cfg(not(any(unix, windows)))]
    {
        Ok(ProcessSnapshot {})
    }
}

#[cfg(all(any(test, feature = "test-support"), unix))]
pub fn inspect(session: &PtySession) -> std::io::Result<Option<Foreground>> {
    inspect_with_snapshot(session, &capture_process_snapshot()?)
}

#[cfg(all(any(test, feature = "test-support"), unix))]
pub fn inspect_with_snapshot(
    session: &PtySession,
    snapshot: &ProcessSnapshot,
) -> std::io::Result<Option<Foreground>> {
    Ok(observe_with_snapshot(session, snapshot)?.map(|observed| observed.foreground))
}

/// Observe one session against a process listing already captured for this tick.
pub fn observe_with_snapshot(
    session: &PtySession,
    snapshot: &ProcessSnapshot,
) -> std::io::Result<Option<Observation>> {
    platform::observe_with_snapshot(session, snapshot)
}

/// [`observe_with_snapshot`], and whether no agent can be left in the pane.
#[cfg(windows)]
pub fn observe_for_quit(
    session: &PtySession,
    snapshot: &ProcessSnapshot,
) -> std::io::Result<Option<(Observation, bool)>> {
    platform::observe_for_quit(session, snapshot)
}

/// Runners whose first non-flag argument names what the pane is doing (`bun dev`, `cargo test`).
const TASK_RUNNERS: [&str; 11] = [
    "bun", "npm", "pnpm", "yarn", "npx", "bunx", "cargo", "make", "go", "deno", "just",
];

/// A runner's own verbs that only say "run what follows".
const RUNNER_VERBS: [&str; 3] = ["run", "exec", "x"];

/// Longest foreground label, in characters.
const PROGRAM_LABEL_CHARS: usize = 40;

/// A short display name for a command line: the executable, plus the task a runner or
/// interpreter was handed (`bun run dev` is `bun dev`, `node server.js` is `node server`).
fn program_label(command: &str) -> Option<String> {
    let tokens = command_tokens(command);
    let name = executable_name(tokens.first()?).trim_start_matches('-');
    if name.is_empty() {
        return None;
    }
    let mut label = name.to_owned();
    if is_named(name, &TASK_RUNNERS) || is_interpreter(name) {
        let task = tokens
            .iter()
            .skip(1)
            .copied()
            .filter(|token| !token.starts_with('-'))
            .find(|token| !is_named(token, &RUNNER_VERBS))
            .map(agent_name)
            .filter(|task| !task.is_empty());
        if let Some(task) = task {
            label.push(' ');
            label.push_str(task);
        }
    }
    Some(label.chars().take(PROGRAM_LABEL_CHARS).collect())
}

/// Parses `KERN_PROCARGS2`: `argc` (i32 native-endian), exec path, NUL padding, then argv.
/// Returns `(exec_path, argv)`.
pub fn parse_procargs2(buffer: &[u8]) -> Option<(String, Vec<String>)> {
    let argc = i32::from_ne_bytes(buffer.get(..4)?.try_into().ok()?);
    if argc <= 0 {
        return None;
    }
    let mut rest = &buffer[4..];
    let end = rest.iter().position(|b| *b == 0)?;
    let exec = String::from_utf8(rest[..end].to_vec()).ok()?;
    rest = &rest[end..];
    let start = rest.iter().position(|b| *b != 0)?;
    rest = &rest[start..];
    let mut argv = Vec::with_capacity(argc as usize);
    for part in rest.split(|b| *b == 0).take(argc as usize) {
        argv.push(String::from_utf8(part.to_vec()).ok()?);
    }
    (argv.len() == argc as usize).then_some((exec, argv))
}

/// A macOS process's exec path and argv (`KERN_PROCARGS2`), `None` when it is unreadable
/// (another user's process, a zombie, or one that exited).
#[cfg(target_os = "macos")]
pub fn procargs(pid: libc::pid_t) -> Option<(String, Vec<String>)> {
    let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid];
    let mut len: libc::size_t = 0;
    let ok = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            3,
            std::ptr::null_mut(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    if ok != 0 || len == 0 {
        return None;
    }
    let mut buffer = vec![0u8; len];
    let ok = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            3,
            buffer.as_mut_ptr().cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    if ok != 0 {
        return None;
    }
    buffer.truncate(len);
    parse_procargs2(&buffer)
}

/// A pane's foreground program as the inventory labels it.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ForegroundProgram {
    /// A short display name: the executable, plus a runner's task (`bun dev`, `cargo test`).
    pub name: String,
    /// The pane's own shell is at its prompt, so the cwd says more than the name does.
    pub shell: bool,
}

/// What holds a pane's foreground, as the session inventory labels it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ForegroundLabel {
    /// An agent, by the id it is published under: the pane is titled by its conversation.
    Agent(String),
    Program(ForegroundProgram),
}

/// The program holding a pane's foreground, labelled for the session inventory. `None` when the
/// listing cannot say.
pub fn foreground_label(
    session: &PtySession,
    snapshot: &ProcessSnapshot,
) -> Option<ForegroundLabel> {
    let (command, own_shell) = platform::foreground_command(session, snapshot)?;
    if let Some(agent) = agent_identity(&command) {
        return Some(ForegroundLabel::Agent(published_agent_id(agent)));
    }
    Some(ForegroundLabel::Program(ForegroundProgram {
        name: program_label(&command)?,
        shell: own_shell && is_shell(&command),
    }))
}

#[cfg(unix)]
mod platform {
    use super::*;

    /// The command line of the pane's foreground group leader (any member when the leader is not
    /// listed), and whether it is the pane's own shell.
    pub(super) fn foreground_command(
        session: &PtySession,
        snapshot: &ProcessSnapshot,
    ) -> Option<(String, bool)> {
        let group = session.foreground_process_group().ok()??;
        let (shell, _) = pane_program(&snapshot.processes, &snapshot.index, session.pid()?);
        let rows = snapshot.index.by_group.get(&group)?;
        let mut members = rows.iter().map(|row| &snapshot.processes[*row]);
        let process = members
            .clone()
            .find(|process| process.pid == Some(group))
            .or_else(|| members.next())?;
        Some((process.command().to_owned(), process.pid == Some(shell)))
    }

    pub(super) fn observe_with_snapshot(
        session: &PtySession,
        // The tick's shared listing, filtered by this session's own foreground process group.
        snapshot: &ProcessSnapshot,
    ) -> std::io::Result<Option<Observation>> {
        let Some(shell) = session.pid() else {
            return Ok(None);
        };
        let Some(group) = session.foreground_process_group()? else {
            return Ok(None);
        };
        let tty = session
            .slave_tty_name()
            .as_deref()
            .and_then(listing::pane_tty);
        /// Each pane's [`Unread`], keyed by its shell's pid; only panes that have any.
        static UNREAD: parking_lot::Mutex<Vec<(u32, Unread)>> = parking_lot::Mutex::new(Vec::new());
        let observed = {
            let mut panes = UNREAD.lock();
            panes.retain(|(pid, _)| snapshot.processes.iter().any(|p| p.pid == Some(*pid)));
            let mut unread = match panes.iter().position(|(pid, _)| *pid == shell) {
                Some(index) => panes.swap_remove(index).1,
                None => Unread::default(),
            };
            let observed = classify_indexed(
                &snapshot.processes,
                &snapshot.index,
                shell,
                group,
                tty,
                &mut unread,
            );
            if !unread.0.is_empty() {
                panes.push((shell, unread));
            }
            observed
        };
        // Ownership can change while this session is classified. A mixed snapshot is
        // unknown, not an Other edge that would erase the observed agent.
        if session.foreground_process_group()? != Some(group) {
            return Ok(None);
        }
        Ok(observed)
    }

    /// The pane's processes that may be an agent the last listing could not recognise, by pid and
    /// start time, and how many listings in a row showed each so.
    #[derive(Default)]
    struct Unread(Vec<(Option<u32>, Option<u64>, u8)>);

    impl Unread {
        /// Takes the processes one listing could not read; whether any of them may still be read
        /// by the next.
        fn observe<'a>(&mut self, unread: impl Iterator<Item = &'a Process>) -> bool {
            self.0 = unread
                .map(|process| {
                    let earlier = self
                        .0
                        .iter()
                        .find(|(pid, started, _)| {
                            *pid == process.pid && *started == process.started
                        })
                        .map_or(0, |(_, _, listings)| *listings);
                    (process.pid, process.started, earlier.saturating_add(1))
                })
                .collect();
            self.0
                .iter()
                .any(|(_, _, listings)| *listings <= UNREAD_LISTINGS)
        }
    }

    #[cfg(test)]
    fn classify(
        processes: &[Process],
        shell: u32,
        group: u32,
        tty: Option<u64>,
    ) -> Option<Observation> {
        let index = ListingIndex::new(processes);
        classify_indexed(processes, &index, shell, group, tty, &mut Unread::default())
    }

    /// The pane's program and the processes the pane runs it through, for the pane child `child`.
    /// A pane reaper's stand-in (Linux, [`crate::pane_reaper`]) is the child of a vault-off pane
    /// on a host without a writable cgroup, and its program runs three levels below it: stand-in,
    /// outer reaper, inner reaper, program (the inner reaper's oldest child; a process that left
    /// the pane is reparented to it later). An interactive shell there makes its own process
    /// group, so read through the stand-in it was the foreground `Other`, and the reapers, which
    /// keep the pane as their controlling terminal, kept it from ever reading alone.
    #[cfg(target_os = "linux")]
    fn pane_program(processes: &[Process], index: &ListingIndex, child: u32) -> (u32, Vec<u32>) {
        let row = |pid: u32| {
            index
                .by_group
                .get(&pid)
                .into_iter()
                .flatten()
                .map(|row| &processes[*row])
                .find(|process| process.pid == Some(pid))
        };
        let children = |pid: u32| {
            index
                .by_parent
                .get(&pid)
                .into_iter()
                .flatten()
                .map(|row| &processes[*row])
        };
        let stand_in = row(child).is_some_and(|process| {
            command_tokens(process.command()).get(1).copied()
                == Some(crate::pane_reaper::SUBCOMMAND)
        });
        let program = stand_in
            .then(|| {
                let outer = children(child).find_map(|process| process.pid)?;
                let inner = children(outer).find_map(|process| process.pid)?;
                let program = children(inner)
                    .filter(|process| process.pid.is_some())
                    .min_by_key(|process| process.started.unwrap_or(u64::MAX))?
                    .pid?;
                Some((program, vec![child, outer, inner]))
            })
            .flatten();
        program.unwrap_or((child, Vec::new()))
    }

    #[cfg(not(target_os = "linux"))]
    fn pane_program(_: &[Process], _: &ListingIndex, child: u32) -> (u32, Vec<u32>) {
        (child, Vec::new())
    }

    /// Classifies the pane whose child is `child`, whose foreground group is `group` and whose
    /// terminal is the device `tty`. Only the rows in the group, under the shell or on the
    /// terminal can change the answer, so only those are visited.
    fn classify_indexed(
        processes: &[Process],
        index: &ListingIndex,
        child: u32,
        group: u32,
        tty: Option<u64>,
        unread: &mut Unread,
    ) -> Option<Observation> {
        let (shell, between) = pane_program(processes, index, child);
        let mut shell_foreground = false;
        // The pane's processes that may be an agent this listing could not recognise.
        let mut unrecognised = Vec::new();
        // The foreground group always has a member; a shared listing taken before the group
        // formed has none, and that mixed snapshot is unknown rather than an Other edge.
        let mut group_listed = false;
        // Any row besides the shell that is its child, shares the foreground group or has the
        // pane as its controlling terminal: a writer reparented away from the shell (its parent
        // exited) keeps the pane as its controlling terminal in a group of its own. A row whose
        // pid did not parse counts too: unreadable is not absent. A pane whose terminal is
        // unknown can never prove its shell alone.
        let mut accompanied = tty.is_none();
        // Every agent process the pane holds: (pid, parent, in the foreground group, name).
        let mut agents = Vec::new();
        for process in index
            .pane_rows(shell, group, tty)
            .into_iter()
            .map(|row| &processes[row])
        {
            let (pid, parent, pgid) = (process.pid, process.parent, process.pgid);
            if pid.is_some_and(|pid| between.contains(&pid)) {
                continue;
            }
            group_listed |= pgid == Some(group);
            let on_pane = tty.is_some() && process.tty == tty;
            accompanied |=
                pid != Some(shell) && (parent == Some(shell) || pgid == Some(group) || on_pane);
            // A suspended/background agent is still alive: do not call shell ownership exit.
            if pgid == Some(group) || parent == Some(shell) {
                // An exited process still listed (nobody reaped it) is no longer an agent.
                let agent = (!process.exited)
                    .then(|| agent_identity(process.command()))
                    .flatten();
                if let Some(name) = agent {
                    agents.push((pid, parent, pgid == Some(group), name));
                } else if pid != Some(shell) && process.may_hide_an_agent() {
                    unrecognised.push(process);
                }
            }
            if pid == Some(shell) && pgid == Some(group) && is_shell(process.command()) {
                shell_foreground = true;
            }
        }
        let unrecognised = unread.observe(unrecognised.into_iter());
        // The parent map serves only the agent ancestry walk; a listing without an agent row
        // (the common case) never pays for hashing the whole table.
        let picked = if agents.is_empty() {
            None
        } else {
            let parents = index.parents(processes);
            pick_agent(&agents, |pid| parents.get(&pid).copied())
        };
        if let Some((pid, name)) = picked {
            return pid.map(|pid| Observation {
                foreground: Foreground::Agent { pid, agent: name },
                shell_alone: false,
            });
        }
        // The shell in front ends an agent at once, and an agent started by a wrapper shares the
        // shell's group: one that could not be read yet is unknown, not gone.
        if !group_listed || (shell_foreground && unrecognised) {
            return None;
        }
        Some(if shell_foreground {
            Observation {
                foreground: Foreground::Shell,
                shell_alone: !accompanied,
            }
        } else {
            Observation {
                foreground: Foreground::Other,
                shell_alone: false,
            }
        })
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        /// pts/3, pts/9 and a macOS ttys002, as device numbers.
        const PTS3: u64 = 0x8803;
        const PTS9: u64 = 0x8809;
        const TTYS002: u64 = 0x1000002;

        fn row(pid: u32, parent: u32, pgid: u32, tty: Option<u64>, command: &str) -> Process {
            Process {
                pid: Some(pid),
                parent: Some(parent),
                pgid: Some(pgid),
                tty,
                name: String::new(),
                started: None,
                exited: false,
                command: std::sync::OnceLock::from(command.to_string()),
            }
        }

        /// The return-shell wrapper and its agent share one group, so the wrapper reads as the
        /// shell in front whenever the agent is not recognised.
        #[test]
        fn an_agent_whose_arguments_cannot_be_read_is_not_gone() {
            let pane = Some(PTS3);
            // No system hands out this pid, so its command line cannot be read.
            let unread = |name: &str| {
                let mut process = row(999_999_999, 100, 100, pane, "");
                process.name = name.to_string();
                process.command = std::sync::OnceLock::new();
                [row(100, 1, 100, pane, "/bin/sh -c wrapper"), process]
            };
            let running = [
                row(100, 1, 100, pane, "/bin/sh -c wrapper"),
                row(200, 100, 100, pane, "node /opt/bin/codex"),
            ];
            let mut transition = ProcessTransition::default();
            let mut memory = Unread::default();
            let mut foreground = |rows: &[Process]| {
                let index = ListingIndex::new(rows);
                classify_indexed(rows, &index, 100, 100, pane, &mut memory)
                    .map(|observed| observed.foreground)
            };
            assert_eq!(
                transition.observe(foreground(&running)),
                Some(AgentProcessEdge::Observed)
            );
            for _ in 0..UNREAD_LISTINGS {
                assert_eq!(transition.observe(foreground(&unread("node"))), None);
                assert!(transition.holds_agent());
            }
            // Once it is read, a later exec of the same process counts from the start again.
            assert_eq!(transition.observe(foreground(&running)), None);
            assert_eq!(transition.observe(foreground(&unread("node"))), None);
            assert!(transition.holds_agent());
            // A program that runs no scripts hides no agent, and the prompt still ends one.
            assert_eq!(foreground(&unread("sleep")), Some(Foreground::Shell));
            assert_eq!(
                transition.observe(foreground(&running[..1])),
                Some(AgentProcessEdge::Released)
            );
        }

        /// A background `sudo python3` (its arguments are never readable) or a child nobody reaps
        /// must not hold an agent that quit.
        #[test]
        fn a_child_that_is_never_readable_does_not_hold_the_agent() {
            let pane = Some(PTS3);
            let listing = |agent: bool, exited: bool| {
                // No system hands out this pid, so its command line cannot be read.
                let mut child = row(999_999_999, 100, 300, pane, "");
                child.name = "python3".to_string();
                child.exited = exited;
                child.command = std::sync::OnceLock::new();
                let mut rows = vec![row(100, 1, 100, pane, "-bash"), child];
                if agent {
                    rows.push(row(200, 100, 200, pane, "node /opt/bin/codex"));
                }
                rows
            };
            let observe = |memory: &mut Unread, group: u32, rows: &[Process]| {
                let index = ListingIndex::new(rows);
                classify_indexed(rows, &index, 100, group, pane, memory)
                    .map(|observed| observed.foreground)
            };
            let agent = Some(Foreground::Agent {
                pid: 200,
                agent: "codex",
            });

            // The child starts as the agent quits: unknown for the first listings only.
            let mut memory = Unread::default();
            for _ in 0..UNREAD_LISTINGS {
                assert_eq!(observe(&mut memory, 100, &listing(false, false)), None);
            }
            for _ in 0..2 {
                assert_eq!(
                    observe(&mut memory, 100, &listing(false, false)),
                    Some(Foreground::Shell)
                );
            }

            // The listings that showed it beside the agent count too, so the exit shows at once.
            let mut memory = Unread::default();
            for _ in 0..UNREAD_LISTINGS {
                assert_eq!(observe(&mut memory, 200, &listing(true, false)), agent);
            }
            assert_eq!(
                observe(&mut memory, 100, &listing(false, false)),
                Some(Foreground::Shell)
            );

            // A zombie runs nothing, whatever its name: neither an interpreter that may hide an
            // agent nor an agent, under the shell or in the shell's own group.
            assert_eq!(
                observe(&mut Unread::default(), 100, &listing(false, true)),
                Some(Foreground::Shell)
            );
            for (name, group) in [("claude", 300), ("claude", 100), ("codex", 100)] {
                let mut rows = [
                    row(100, 1, 100, pane, "-bash"),
                    row(200, 100, group, pane, name),
                ];
                assert!(matches!(
                    observe(&mut Unread::default(), 100, &rows),
                    Some(Foreground::Agent { pid: 200, .. })
                ));
                rows[1].exited = true;
                assert_eq!(
                    observe(&mut Unread::default(), 100, &rows),
                    Some(Foreground::Shell),
                    "an exited {name} in group {group}"
                );
            }
        }

        #[test]
        fn the_shell_is_alone_only_without_a_child_or_a_foreground_companion() {
            let shell = |alone| {
                Some(Observation {
                    foreground: Foreground::Shell,
                    shell_alone: alone,
                })
            };
            let pane = Some(PTS3);
            let prompt = [
                row(1, 0, 1, None, "launchd"),
                row(100, 1, 100, pane, "-bash"),
            ];
            assert_eq!(classify(&prompt, 100, 100, pane), shell(true));
            // A pane whose terminal is unknown cannot prove anything absent.
            assert_eq!(classify(&prompt, 100, 100, None), shell(false));
            // A background job (its own group) is a live child: whatever reported may be it.
            let job = [
                row(100, 1, 100, pane, "-bash"),
                row(300, 100, 300, pane, "sleep"),
            ];
            assert_eq!(classify(&job, 100, 100, pane), shell(false));
            // A child that has not taken its own group yet, or a zombie not reaped yet.
            let forked = [
                row(100, 1, 100, pane, "-bash"),
                row(301, 100, 100, pane, "bash"),
            ];
            assert_eq!(classify(&forked, 100, 100, pane), shell(false));
            // A row whose pid did not parse is not evidence of absence.
            let unreadable = [
                row(100, 1, 100, pane, "-bash"),
                Process {
                    pid: None,
                    parent: Some(100),
                    pgid: Some(302),
                    tty: None,
                    name: String::new(),
                    started: None,
                    exited: false,
                    command: std::sync::OnceLock::new(),
                },
            ];
            assert_eq!(classify(&unreadable, 100, 100, pane), shell(false));
            // Another program in front is never alone, and a listing without the group is unknown.
            let other = [
                row(100, 1, 100, pane, "-bash"),
                row(400, 100, 400, pane, "vim"),
            ];
            assert_eq!(
                classify(&other, 100, 400, pane),
                Some(Observation {
                    foreground: Foreground::Other,
                    shell_alone: false,
                })
            );
            assert_eq!(classify(&prompt, 100, 500, pane), None);
        }

        /// sps n2: in a vault-off pane on a host without a writable cgroup the pane child is a
        /// pane reaper's stand-in, and the interactive shell runs below the two reapers in a group
        /// of its own. At its prompt the pane reads as its shell, alone; read through the stand-in
        /// (44433dd01) it was `Other` and never alone, the reapers holding the pane's terminal.
        #[cfg(target_os = "linux")]
        #[test]
        fn a_shell_below_pane_reapers_is_the_panes_shell() {
            let pane = Some(PTS3);
            let stand_in = format!(
                "/proc/self/exe {} -- /bin/bash -bash",
                crate::pane_reaper::SUBCOMMAND
            );
            let mut listing = vec![
                row(1, 0, 1, None, "init"),
                row(100, 1, 100, pane, &stand_in),
                row(101, 100, 101, pane, &stand_in),
                row(102, 101, 102, pane, &stand_in),
                row(103, 102, 103, pane, "-bash"),
            ];
            assert_eq!(
                classify(&listing, 100, 103, pane),
                Some(Observation {
                    foreground: Foreground::Shell,
                    shell_alone: true,
                })
            );
            // A job of the shell keeps it accompanied, and a program in front is not the shell.
            listing.push(row(104, 103, 104, pane, "vim"));
            assert_eq!(
                classify(&listing, 100, 104, pane),
                Some(Observation {
                    foreground: Foreground::Other,
                    shell_alone: false,
                })
            );
            assert_eq!(
                classify(&listing, 100, 103, pane),
                Some(Observation {
                    foreground: Foreground::Shell,
                    shell_alone: false,
                })
            );
        }

        /// A live agent that is not in front (suspended, or its group not in front yet) is still
        /// the pane's agent, so the shell in front of it is no evidence of its exit.
        #[test]
        fn a_live_agent_behind_its_shell_is_not_read_as_the_shell() {
            let pane = Some(PTS3);
            let rows = [
                row(100, 1, 100, pane, "-bash"),
                row(300, 100, 300, pane, "claude"),
            ];
            assert_eq!(
                classify(&rows, 100, 100, pane),
                Some(Observation {
                    foreground: Foreground::Agent {
                        pid: 300,
                        agent: "claude",
                    },
                    shell_alone: false,
                })
            );
        }

        /// Review N2: a writer whose parent exited (reparented to init or a subreaper) in a
        /// background group of its own is neither the shell's child nor in its foreground group,
        /// yet it still has the pane as its controlling terminal and can write to it. Its live
        /// report must survive a refresh that otherwise finds the shell alone.
        #[test]
        fn a_detached_writer_on_the_pane_terminal_keeps_the_shell_accompanied() {
            for pane in [PTS3, TTYS002] {
                let mut rows = vec![
                    row(1, 0, 1, None, "init"),
                    row(100, 1, 100, Some(pane), "-bash"),
                    // Another pane's process and a daemon without a terminal are no company.
                    row(200, 1, 200, Some(PTS9), "vim"),
                    row(201, 1, 201, None, "sshd"),
                ];
                let observed = classify(&rows, 100, 100, Some(pane)).expect("shell in front");
                assert!(
                    observed.shell_alone,
                    "{pane:#x}: nothing else is on the pane"
                );
                rows.push(row(500, 1, 500, Some(pane), "reporter --watch"));
                let observed = classify(&rows, 100, 100, Some(pane)).expect("shell in front");
                assert_eq!(
                    observed,
                    Observation {
                        foreground: Foreground::Shell,
                        shell_alone: false,
                    },
                    "{pane:#x}: the reparented writer is still on the pane"
                );
            }
        }

        /// A row whose command line cannot be read is classified by its kernel name, as `ps`
        /// showed it.
        #[test]
        fn an_unreadable_command_line_falls_back_to_the_process_name() {
            let unreadable = Process {
                // No live process has this pid, so its command line is unreadable.
                pid: Some(u32::MAX),
                parent: Some(100),
                pgid: Some(400),
                tty: Some(PTS3),
                name: "claude".to_string(),
                started: None,
                exited: false,
                command: std::sync::OnceLock::new(),
            };
            assert_eq!(unreadable.command(), "claude");
        }

        /// The command line is read after the listing. When the pid no longer names the listed
        /// process (reused: another start time; exec'd since: another name), its command line
        /// belongs to another program and the row keeps its listed name instead.
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        #[test]
        fn a_command_line_is_used_only_while_the_pid_is_still_the_listed_process() {
            let listed = |name: &str, started: Option<u64>| Process {
                pid: Some(std::process::id()),
                parent: None,
                pgid: None,
                tty: None,
                name: name.to_string(),
                started,
                exited: false,
                command: std::sync::OnceLock::new(),
            };
            let own = listing::row(std::process::id()).expect("this process is listed");
            assert!(own.started.is_some(), "the listing records a start time");
            let current = listed(&own.name, own.started);
            assert_ne!(current.command(), own.name, "the live command line is read");
            let reused = listed(&own.name, own.started.map(|started| started + 1));
            assert_eq!(reused.command(), own.name);
            let execed = listed("sh", own.started);
            assert_eq!(execed.command(), "sh");
        }
    }
}

#[cfg(windows)]
mod platform {
    use super::*;

    /// ConPTY has no foreground group: the newest child the shell started is what the user ran
    /// last, and with none the shell itself is in front.
    pub(super) fn foreground_command(
        session: &PtySession,
        snapshot: &ProcessSnapshot,
    ) -> Option<(String, bool)> {
        let shell = session.pid()?;
        let shell_row = snapshot.processes.iter().find(|p| p.pid == shell)?;
        let child = snapshot
            .processes
            .iter()
            .filter(|p| p.parent == shell && p.pid != shell)
            // A reused parent pid is not this shell: a child is never older than its parent.
            .filter(|p| match (shell_row.created, p.created) {
                (Some(parent), Some(own)) => parent <= own,
                _ => true,
            })
            .filter(|p| !is_named(executable_name(&p.name), &["conhost", "OpenConsole"]))
            .max_by_key(|p| p.created.unwrap_or(i64::MIN));
        let row = child.unwrap_or(shell_row);
        let command = row
            .command()
            .map(str::to_owned)
            .unwrap_or_else(|| row.name.clone());
        Some((command, child.is_none()))
    }

    pub(super) fn observe_with_snapshot(
        session: &PtySession,
        snapshot: &ProcessSnapshot,
    ) -> std::io::Result<Option<Observation>> {
        Ok(observe_for_quit(session, snapshot)?.map(|(observed, _)| observed))
    }

    pub(super) fn observe_for_quit(
        session: &PtySession,
        snapshot: &ProcessSnapshot,
    ) -> std::io::Result<Option<(Observation, bool)>> {
        /// Each pane's [`Lineage`], keyed by its shell's pid. A shell no longer listed has
        /// exited, and its memory with it.
        static LINEAGES: parking_lot::Mutex<Vec<(u32, Lineage)>> =
            parking_lot::Mutex::new(Vec::new());
        let Some(shell) = session.pid() else {
            return Ok(None);
        };
        let mut lineages = LINEAGES.lock();
        lineages.retain(|(pid, _)| snapshot.processes.iter().any(|p| p.pid == *pid));
        let mut own = match lineages.iter().position(|(pid, _)| *pid == shell) {
            Some(index) => lineages.swap_remove(index).1,
            None => Lineage::default(),
        };
        let observed = classify_quit(&snapshot.processes, shell, &mut own, &lineages);
        lineages.push((shell, own));
        Ok(observed)
    }

    /// Whether two creation times may name the same process: unknown matches anything.
    fn may_match(a: Option<i64>, b: Option<i64>) -> bool {
        match (a, b) {
            (Some(a), Some(b)) => a == b,
            _ => true,
        }
    }

    /// What earlier listings showed of one pane's shell tree. The process table is the whole
    /// logon session's, so without it an orphan from anywhere (a launcher-style app started in
    /// another pane) would keep every ConPTY shell accompanied.
    ///
    /// Limit: a pane stops counting another pane's orphan only when a listing showed that
    /// process itself inside the other pane's shell tree (a parent seen there is not enough:
    /// parent pids are reused). A launcher that starts its app and exits between two listings
    /// (they follow pane activity, at most one per 2s per pane) leaves an orphan no listing
    /// ever tied to a pane, even when the launcher itself was listed. Every pane whose shell
    /// started before it must keep counting it as company for as long as it lives: it may be
    /// the writer of that pane's pending report, and nothing in the process table tells which
    /// console it holds. Such a
    /// report is then released only by a prompt start, a clear or a newer report.
    #[derive(Default)]
    struct Lineage {
        /// The creation time of the shell this memory belongs to; a different one is a new shell
        /// under a reused pid and starts over.
        shell_created: Option<i64>,
        /// `None` until a listing has classified this pane: without history every possible
        /// orphan counts.
        history: Option<History>,
    }

    #[derive(Default)]
    struct History {
        /// The shell's descendants earlier listings showed, with their creation times: positive
        /// evidence the process came from this pane.
        seen: HashMap<u32, Option<i64>>,
        /// Possible orphans counted as company without such evidence (no history yet, or born
        /// and orphaned between listings). They keep counting while no other pane's listing
        /// shows them as its own descendant.
        adopted: HashMap<u32, Option<i64>>,
        /// The subset of `seen` linked to the shell by parent links whose creation times are
        /// known and ordered (parent no later than child), so a reused parent pid cannot have
        /// made the link. Only these prove to another pane that a process is not its own.
        proven: HashMap<u32, i64>,
        /// Every process of the previous listing whose creation time was known. A process not
        /// in it may have been born and orphaned between listings, so no listing could have
        /// attributed it.
        listed: HashMap<u32, i64>,
    }

    /// Whether `entries` holds `process` itself, or the parent that may have created it.
    fn holds(entries: &HashMap<u32, Option<i64>>, process: &Process) -> bool {
        let itself = entries
            .get(&process.pid)
            .is_some_and(|&created| may_match(created, process.created));
        let parent =
            entries
                .get(&process.parent)
                .is_some_and(|&parent| match (parent, process.created) {
                    (Some(parent), Some(own)) => parent <= own,
                    _ => true,
                });
        itself || parent
    }

    impl Lineage {
        /// Whether an earlier listing showed `process` itself, with the same known creation
        /// time, as a descendant of this pane's shell through creation-ordered parent links:
        /// then no other pane's shell created it.
        fn descended(&self, process: &Process) -> bool {
            let (Some(history), Some(own)) = (&self.history, process.created) else {
                return false;
            };
            history.proven.get(&process.pid) == Some(&own)
        }

        /// Whether the shell tree this memory belongs to may contain the shell `pid` created
        /// at `created`.
        fn contains_shell(&self, pid: u32, created: Option<i64>) -> bool {
            self.history.as_ref().is_some_and(|history| {
                history
                    .seen
                    .get(&pid)
                    .is_some_and(|&seen| may_match(seen, created))
            })
        }

        /// Whether `process`, a possible orphan, may have come from this pane: an earlier
        /// listing showed it or its parent in the shell's tree, or, unless another pane's
        /// listing showed it as that pane's descendant (`elsewhere`), no history yet, the
        /// previous listing did not show it, or it was counted before. Unknown creation times
        /// count as possible.
        fn may_own(&self, process: &Process, elsewhere: bool) -> bool {
            let Some(history) = &self.history else {
                return !elsewhere;
            };
            if holds(&history.seen, process) {
                return true;
            }
            let unattributable = process
                .created
                .is_none_or(|own| history.listed.get(&process.pid) != Some(&own));
            !elsewhere && (unattributable || holds(&history.adopted, process))
        }

        /// Remembers this listing's descendants of the shell, the `orphans` it counted as
        /// company without such evidence, those other panes own (`elsewhere`) and the listing.
        fn record(
            &mut self,
            processes: &[Process],
            shell: u32,
            descendants: &[u32],
            orphans: &[&Process],
            elsewhere: &[&Process],
        ) {
            let history = self.history.get_or_insert_with(History::default);
            for p in processes {
                if p.pid != shell && descendants.contains(&p.pid) {
                    history.seen.insert(p.pid, p.created);
                }
            }
            let mut ordered = vec![shell];
            loop {
                let before = ordered.len();
                for p in processes {
                    if ordered.contains(&p.pid) {
                        continue;
                    }
                    let linked = processes.iter().any(|parent| {
                        parent.pid == p.parent
                            && ordered.contains(&parent.pid)
                            && matches!(
                                (parent.created, p.created),
                                (Some(parent), Some(own)) if parent <= own
                            )
                    });
                    if linked {
                        ordered.push(p.pid);
                    }
                }
                if ordered.len() == before {
                    break;
                }
            }
            for p in processes {
                if p.pid == shell || !ordered.contains(&p.pid) {
                    continue;
                }
                if let Some(created) = p.created {
                    history.proven.insert(p.pid, created);
                }
            }
            for p in orphans {
                if !holds(&history.seen, p) {
                    history.adopted.insert(p.pid, p.created);
                }
            }
            for p in elsewhere {
                history.adopted.remove(&p.pid);
            }
            let live = |pid: &u32, created: &mut Option<i64>| {
                processes
                    .iter()
                    .any(|p| (p.pid == *pid && may_match(p.created, *created)) || p.parent == *pid)
            };
            history.seen.retain(live);
            history.adopted.retain(live);
            history.proven.retain(|pid, created| {
                processes
                    .iter()
                    .any(|p| p.pid == *pid && p.created == Some(*created))
            });
            history.listed = processes
                .iter()
                .filter_map(|p| p.created.map(|created| (p.pid, created)))
                .collect();
        }
    }

    /// Whether `process`, outside the shell's descendant tree, may still be a descendant whose
    /// parent chain broke: its parent exited (not listed, or the pid now names a process created
    /// after it), it runs in the shell's logon session and it started after the shell did.
    /// Anything unknown counts as possible: absence of a parent link is not proof of unrelation.
    fn maybe_orphaned_descendant(
        processes: &[Process],
        shell: &Process,
        process: &Process,
    ) -> bool {
        let same_session = match (process.session, shell.session) {
            (Some(own), Some(pane)) => own == pane,
            _ => true,
        };
        let after_shell = match (process.created, shell.created) {
            (Some(own), Some(started)) => own >= started,
            _ => true,
        };
        let orphaned = match processes.iter().find(|parent| parent.pid == process.parent) {
            None => true,
            Some(parent) => match (parent.created, process.created) {
                (Some(parent), Some(own)) => parent > own,
                _ => true,
            },
        };
        same_session && after_shell && orphaned
    }

    #[cfg(test)]
    fn classify(
        processes: &[Process],
        shell: u32,
        lineage: &mut Lineage,
        others: &[(u32, Lineage)],
    ) -> Option<Observation> {
        classify_quit(processes, shell, lineage, others).map(|(observed, _)| observed)
    }

    /// Whether `orphan` or anything under it is an agent, or cannot be read and so may be one.
    fn may_hold_agent(processes: &[Process], orphan: &Process) -> bool {
        let mut tree = vec![orphan];
        let mut next = 0;
        while let Some(&process) = tree.get(next) {
            next += 1;
            if !is_named(executable_name(&process.name), &["conhost", "OpenConsole"])
                && (agent_identity(&process.name).is_some()
                    || process
                        .command()
                        .is_none_or(|command| agent_identity(command).is_some()))
            {
                return true;
            }
            for child in processes {
                if child_of(child, process) && !tree.iter().any(|seen| seen.pid == child.pid) {
                    tree.push(child);
                }
            }
        }
        false
    }

    /// A reused parent pid is not this parent: a child is never older.
    fn child_of(child: &Process, parent: &Process) -> bool {
        child.parent == parent.pid
            && child
                .created
                .zip(parent.created)
                .is_none_or(|(child, parent)| child >= parent)
    }

    /// Classifies the pane whose shell is `shell` against the whole process table, with the
    /// memory of its own earlier listings and those of the `others` panes (keyed by shell pid).
    /// The flag says that no agent can be left in the pane: unlike `shell_alone`, it ignores an
    /// orphan that is readably something else.
    fn classify_quit(
        processes: &[Process],
        shell: u32,
        lineage: &mut Lineage,
        others: &[(u32, Lineage)],
    ) -> Option<(Observation, bool)> {
        // A complete descendant snapshot supplies positive child-exit evidence;
        // shell-with-no-descendants is the conservative fallback.
        let shell_row = processes
            .iter()
            .find(|p| p.pid == shell && is_shell(&p.name))?;
        if lineage.shell_created != shell_row.created {
            *lineage = Lineage {
                shell_created: shell_row.created,
                history: None,
            };
        }
        let mut descendants = vec![shell];
        loop {
            let before = descendants.len();
            for p in processes {
                let linked = processes
                    .iter()
                    .any(|parent| descendants.contains(&parent.pid) && child_of(p, parent));
                if linked && !descendants.contains(&p.pid) {
                    descendants.push(p.pid);
                }
            }
            if descendants.len() == before {
                break;
            }
        }
        let agent = processes
            .iter()
            .filter(|p| p.pid != shell && descendants.contains(&p.pid))
            .find_map(|p| {
                agent_identity(&p.name)
                    .or_else(|| p.command().and_then(agent_identity))
                    .map(|name| (p.pid, name))
            });
        // The shell with no descendant at all owns the foreground. It is alone only when no
        // process could be a descendant whose middle process exited (ConPTY keeps such a
        // grandchild attached to the pane, so it can still write there) and this pane's
        // history may own (see [`Lineage`]). A process another pane's listing showed as its
        // descendant came from that pane's shell, unless one shell runs inside the other.
        let in_front = descendants.len() == 1;
        let unrelated: Vec<&(u32, Lineage)> = others
            .iter()
            .filter(|(pid, other)| {
                *pid != shell
                    && processes.iter().any(|p| {
                        p.pid == *pid
                            && p.created.is_some()
                            && p.created == other.shell_created
                            && is_shell(&p.name)
                    })
                    && !other.contains_shell(shell, shell_row.created)
                    && !lineage.contains_shell(*pid, other.shell_created)
            })
            .collect();
        let mut orphans = Vec::new();
        let mut elsewhere = Vec::new();
        let candidates = processes.iter().filter(|p| {
            !descendants.contains(&p.pid) && maybe_orphaned_descendant(processes, shell_row, p)
        });
        for p in candidates {
            let owned = unrelated.iter().any(|(_, other)| other.descended(p));
            if owned {
                elsewhere.push(p);
            }
            if lineage.may_own(p, owned) {
                orphans.push(p);
            }
        }
        lineage.record(processes, shell, &descendants, &orphans, &elsewhere);
        if let Some((pid, agent)) = agent {
            let observed = Observation {
                foreground: Foreground::Agent { pid, agent },
                shell_alone: false,
            };
            return Some((observed, false));
        }
        let observed = Observation {
            foreground: if in_front {
                Foreground::Shell
            } else {
                Foreground::Other
            },
            shell_alone: in_front && orphans.is_empty(),
        };
        let no_agent = in_front
            && !orphans
                .iter()
                .any(|orphan| may_hold_agent(processes, orphan));
        Some((observed, no_agent))
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        /// A row in logon session 1 created at `created`.
        fn at(pid: u32, parent: u32, name: &str, created: i64) -> Process {
            Process {
                pid,
                parent,
                name: name.to_string(),
                command: std::sync::OnceLock::from(None),
                session: Some(1),
                created: Some(created),
            }
        }

        /// A row in session 1 whose creation order follows its pid.
        fn row(pid: u32, parent: u32, name: &str) -> Process {
            at(pid, parent, name, i64::from(pid))
        }

        /// A pane's first listing: no history to attribute anything by.
        fn first(processes: &[Process], shell: u32) -> Option<Observation> {
            classify(processes, shell, &mut Lineage::default(), &[])
        }

        fn shell(alone: bool) -> Option<Observation> {
            Some(Observation {
                foreground: Foreground::Shell,
                shell_alone: alone,
            })
        }

        #[test]
        fn a_process_older_than_the_shell_is_not_its_child() {
            // 40 outlived a dead shell whose pid the pane's shell now has.
            let listing = [at(100, 30, "pwsh.exe", 200), at(40, 100, "claude.exe", 100)];
            assert_eq!(first(&listing, 100), shell(true));
        }

        #[test]
        fn only_an_orphan_that_may_be_an_agent_keeps_a_quit_unproven() {
            let gone = |orphan: Process| {
                let listing = [row(100, 30, "pwsh.exe"), orphan];
                classify_quit(&listing, 100, &mut Lineage::default(), &[])
                    .map(|(observed, no_agent)| (observed.shell_alone, no_agent))
            };
            let readable = |name: &str, command: &str| {
                let mut process = row(500, 400, name);
                process.command = std::sync::OnceLock::from(Some(command.to_string()));
                process
            };
            let server = readable("node.exe", "node server.js");
            assert_eq!(gone(server), Some((false, true)));
            let agent = readable("claude.exe", "claude --resume x");
            assert_eq!(gone(agent), Some((false, false)));
            assert_eq!(gone(row(500, 400, "node.exe")), Some((false, false)));
        }

        #[test]
        fn a_conpty_shell_is_alone_only_without_any_descendant() {
            let prompt = [row(4, 0, "System"), row(100, 50, "pwsh.exe")];
            assert_eq!(
                first(&prompt, 100),
                Some(Observation {
                    foreground: Foreground::Shell,
                    shell_alone: true,
                })
            );
            // A grandchild whose parent is still listed keeps the shell accompanied.
            let busy = [
                row(100, 50, "pwsh.exe"),
                row(200, 100, "cmd.exe"),
                row(300, 200, "reporter.exe"),
            ];
            assert_eq!(
                first(&busy, 100),
                Some(Observation {
                    foreground: Foreground::Other,
                    shell_alone: false,
                })
            );
            // No shell row is unknown, never a lone shell.
            assert_eq!(first(&[row(200, 100, "reporter.exe")], 100), None);
        }

        /// Review N2: ConPTY keeps a grandchild attached to the pane after its middle process
        /// exits, and its parent link then names nothing (or a reused pid). Such a writer is no
        /// descendant any more, yet the shell is not alone.
        #[test]
        fn an_orphaned_grandchild_keeps_the_conpty_shell_accompanied() {
            // explorer.exe outlived its launcher long before the shell started: no company.
            let mut rows = vec![row(30, 20, "explorer.exe"), row(100, 30, "pwsh.exe")];
            // An orphan in another logon session cannot hold the pane's console.
            rows.push(Process {
                session: Some(0),
                ..row(700, 650, "updater.exe")
            });
            assert_eq!(first(&rows, 100), shell(true));
            // cmd.exe (pid 200) started reporter.exe and exited.
            let mut orphaned = rows.clone();
            orphaned.push(row(300, 200, "reporter.exe"));
            assert_eq!(first(&orphaned, 100), shell(false));
            // The middle pid was reused by a process created after the reporter.
            let mut reused = rows.clone();
            reused.push(at(300, 200, "reporter.exe", 250));
            reused.push(at(200, 30, "notepad.exe", 400));
            assert_eq!(first(&reused, 100), shell(false));
            // Unknown creation times prove nothing.
            let mut unknown = rows.clone();
            unknown[1].created = None;
            assert_eq!(first(&unknown, 100), shell(false));
        }

        /// Review follow-up: the table is the whole logon session's. A launcher started in
        /// another pane (`code .`) whose middle process exited is an orphan created after this
        /// pane's shell, yet an earlier listing showed it in the other pane's tree: it must not
        /// keep this shell accompanied, or a transient report here never meets a lone shell.
        #[test]
        fn an_orphan_from_another_pane_leaves_the_conpty_shell_alone() {
            let mut lineage = Lineage::default();
            // This pane's shell 100; another pane's shell 150 runs the launcher cli (400),
            // which started the editor (500).
            let before = [
                row(30, 20, "explorer.exe"),
                row(100, 30, "pwsh.exe"),
                row(150, 30, "pwsh.exe"),
                row(400, 150, "cmd.exe"),
                row(500, 400, "Code.exe"),
            ];
            assert_eq!(classify(&before, 100, &mut lineage, &[]), shell(true));
            // The cli exited: the editor is an orphan created after shell 100.
            let after = [
                row(30, 20, "explorer.exe"),
                row(100, 30, "pwsh.exe"),
                row(150, 30, "pwsh.exe"),
                row(500, 400, "Code.exe"),
            ];
            assert_eq!(classify(&after, 100, &mut lineage, &[]), shell(true));
            assert_eq!(classify(&after, 100, &mut lineage, &[]), shell(true));
            // Without history the same listing stays conservative.
            assert_eq!(first(&after, 100), shell(false));
        }

        /// Review LOW-3: a pane's first listing must not adopt for good an orphan another pane's
        /// listing showed as its own descendant. A pane opened after `code .` ran in another
        /// pane and its cli exited sees the editor as an orphan created after its shell.
        #[test]
        fn a_first_listing_leaves_another_panes_orphan_to_that_pane() {
            // Shell 150 ran the cli (400) that started the editor (500); shell 600 (this pane)
            // starts after the editor, which the cli then leaves orphaned.
            let mut other = Lineage::default();
            let launched = [
                row(30, 20, "explorer.exe"),
                row(150, 30, "pwsh.exe"),
                row(400, 150, "cmd.exe"),
                row(500, 400, "Code.exe"),
            ];
            classify(&launched, 150, &mut other, &[]);
            let orphaned = [
                row(30, 20, "explorer.exe"),
                row(150, 30, "pwsh.exe"),
                at(500, 400, "Code.exe", 500),
                at(600, 30, "pwsh.exe", 450),
            ];
            // The pane that ran it keeps it as company.
            assert_eq!(classify(&orphaned, 150, &mut other, &[]), shell(false));
            let others = [(150, other)];
            let mut lineage = Lineage::default();
            assert_eq!(classify(&orphaned, 600, &mut lineage, &others), shell(true));
            assert_eq!(classify(&orphaned, 600, &mut lineage, &others), shell(true));
            // An orphan no pane can attribute is still adopted and kept, listing after listing.
            let mut unknown = orphaned.to_vec();
            unknown.push(at(700, 650, "reporter.exe", 700));
            let mut lineage = Lineage::default();
            assert_eq!(classify(&unknown, 600, &mut lineage, &others), shell(false));
            assert_eq!(classify(&unknown, 600, &mut lineage, &others), shell(false));
            // A shell nested in the other pane's tree shares its descendants: no release.
            let mut nesting = Lineage::default();
            let mut running = launched.to_vec();
            running.push(at(600, 150, "pwsh.exe", 450));
            classify(&running, 150, &mut nesting, &[]);
            let mut nested = orphaned.to_vec();
            nested[3].parent = 150;
            classify(&nested, 150, &mut nesting, &[]);
            let others = [(150, nesting)];
            assert_eq!(
                classify(&nested, 600, &mut Lineage::default(), &others),
                shell(false)
            );
        }

        /// Review LOW-A: a parent link whose parent was created after its child is a reused
        /// pid, not descent. Another pane's walk that went through one proves nothing, so this
        /// pane keeps the orphan as company instead of releasing a report its writer may own.
        #[test]
        fn a_reused_parent_pid_in_another_pane_proves_nothing() {
            // The reporter (800) lost its parent; its parent pid now names a process (900)
            // created later inside shell 150's tree.
            let rows = [
                row(30, 20, "explorer.exe"),
                row(150, 30, "pwsh.exe"),
                at(600, 30, "pwsh.exe", 450),
                row(900, 150, "node.exe"),
                row(800, 900, "reporter.exe"),
            ];
            let mut other = Lineage::default();
            classify(&rows, 150, &mut other, &[]);
            let others = [(150, other)];
            let mut lineage = Lineage::default();
            assert_eq!(classify(&rows, 600, &mut lineage, &others), shell(false));
            assert_eq!(classify(&rows, 600, &mut lineage, &others), shell(false));
        }

        /// The pane's own orphans still count: one an earlier listing showed in the shell's
        /// tree, one born and orphaned between two listings, and one whose creation time is
        /// unknown. Each keeps counting on every later listing while it lives.
        #[test]
        fn this_panes_orphans_keep_the_conpty_shell_accompanied() {
            let base = [row(30, 20, "explorer.exe"), row(100, 30, "pwsh.exe")];
            let with = |extra: &[Process]| {
                let mut rows = base.to_vec();
                rows.extend_from_slice(extra);
                rows
            };

            // cmd.exe (200) under the shell started reporter.exe (300), then exited.
            let mut lineage = Lineage::default();
            let busy = with(&[row(200, 100, "cmd.exe"), row(300, 200, "reporter.exe")]);
            assert_eq!(
                classify(&busy, 100, &mut lineage, &[]),
                Some(Observation {
                    foreground: Foreground::Other,
                    shell_alone: false,
                })
            );
            let orphaned = with(&[row(300, 200, "reporter.exe")]);
            assert_eq!(classify(&orphaned, 100, &mut lineage, &[]), shell(false));
            assert_eq!(classify(&orphaned, 100, &mut lineage, &[]), shell(false));
            assert_eq!(classify(&base, 100, &mut lineage, &[]), shell(true));

            // Born and orphaned between listings: no listing could attribute it elsewhere.
            let mut lineage = Lineage::default();
            assert_eq!(classify(&base, 100, &mut lineage, &[]), shell(true));
            let newborn = with(&[row(310, 290, "reporter.exe")]);
            assert_eq!(classify(&newborn, 100, &mut lineage, &[]), shell(false));
            assert_eq!(classify(&newborn, 100, &mut lineage, &[]), shell(false));

            // An unknown creation time proves nothing, listing after listing.
            let mut lineage = Lineage::default();
            assert_eq!(classify(&base, 100, &mut lineage, &[]), shell(true));
            let unknown = with(&[Process {
                created: None,
                ..row(320, 290, "reporter.exe")
            }]);
            assert_eq!(classify(&unknown, 100, &mut lineage, &[]), shell(false));
            assert_eq!(classify(&unknown, 100, &mut lineage, &[]), shell(false));
        }
    }
}

#[cfg(not(any(unix, windows)))]
mod platform {
    use super::*;
    pub(super) fn foreground_command(
        _: &PtySession,
        _: &ProcessSnapshot,
    ) -> Option<(String, bool)> {
        None
    }

    pub(super) fn observe_with_snapshot(
        _: &PtySession,
        _: &ProcessSnapshot,
    ) -> std::io::Result<Option<Observation>> {
        Ok(None)
    }
}

#[cfg(test)]
mod conversation_tests {
    use super::{is_agent_process, living_in, names_conversation};

    #[test]
    fn a_program_showing_the_transcript_is_not_the_agent() {
        let editor = r"notepad.exe C:\Users\a\.claude\projects\p\c0ffee-1.jsonl";
        assert!(names_conversation(editor, "claude", "c0ffee-1"));
        assert!(!is_agent_process("notepad.exe", Some(editor), "claude"));
        assert!(is_agent_process(
            "claude.exe",
            Some("claude --resume c0ffee-1"),
            "claude"
        ));
    }

    #[test]
    fn a_wrapper_shell_blocks_only_while_an_agent_lives_under_it() {
        let shell = (10, 1, Some(100), "powershell.exe");
        let agent = (11, 10, Some(101), "claude.exe");
        let helper = (12, 10, Some(102), "conhost.exe");
        let none = |_: u32| Some(String::from("helper"));
        let runs = |_: u32| false;
        let unreadable = (14, 10, Some(103), "node.exe");
        assert_eq!(
            living_in(&[shell, unreadable], 10, "claude", |_| None, runs),
            Some(14)
        );
        // It ended after the listing was taken; an agent it started still counts.
        let ended = |pid: u32| pid == 14;
        assert_eq!(
            living_in(&[shell, unreadable], 10, "claude", |_| None, ended),
            None
        );
        let orphan = (15, 14, Some(104), "claude.exe");
        let rows = [shell, unreadable, orphan];
        assert_eq!(living_in(&rows, 10, "claude", |_| None, ended), Some(15));
        assert_eq!(living_in(&rows, 14, "claude", |_| None, ended), Some(15));
        assert_eq!(
            living_in(&[shell, agent, helper], 10, "claude", none, runs),
            Some(11)
        );
        assert_eq!(living_in(&[shell, helper], 10, "claude", none, runs), None);
        assert_eq!(living_in(&[agent], 11, "claude", none, runs), Some(11));
        assert_eq!(living_in(&[shell], 11, "claude", none, runs), None);
        // Older than the shell: the parent pid was reused.
        let stranger = (13, 10, Some(99), "claude.exe");
        assert_eq!(
            living_in(&[shell, stranger], 10, "claude", none, runs),
            None
        );
    }

    #[test]
    fn a_resume_command_line_names_its_conversation_through_any_wrapper() {
        let shell = r"powershell.exe -NoExit -Command & 'C:\bin\Claude.cmd' '--resume' 'c0ffee-1'";
        assert!(names_conversation(shell, "claude", "c0ffee-1"));
        assert!(!names_conversation(shell, "claude", "c0ffee-2"));
        assert!(!names_conversation(shell, "codex", "c0ffee-1"));
        assert!(!names_conversation(
            "notepad c0ffee-1.txt",
            "claude",
            "c0ffee-1"
        ));
        assert!(!names_conversation(shell, "claude", ""));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn procargs2_keeps_spaces_inside_arguments() {
        let mut buf = 3i32.to_ne_bytes().to_vec();
        buf.extend_from_slice(b"/usr/bin/ssh\0\0\0ssh\0-i\0/Users/a b/key\0env=x\0");
        let (exec, argv) = parse_procargs2(&buf).unwrap();
        assert_eq!(exec, "/usr/bin/ssh");
        assert_eq!(argv, vec!["ssh", "-i", "/Users/a b/key"]);
        assert_eq!(parse_procargs2(&0i32.to_ne_bytes()), None);
        assert_eq!(parse_procargs2(&[1, 0]), None);
    }

    /// Waits for a marker the pane itself emits, so no assertion rests on a delay.
    #[cfg(unix)]
    async fn output_until(rx: &mut tokio::sync::mpsc::Receiver<Vec<u8>>, marker: &str) {
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            let mut output = Vec::new();
            while let Some(chunk) = rx.recv().await {
                output.extend(chunk);
                if String::from_utf8_lossy(&output).contains(marker) {
                    return;
                }
            }
            panic!("PTY closed before {marker}");
        })
        .await
        .expect("PTY protocol marker");
    }

    #[test]
    fn agent_identity_uses_executable_or_interpreter_entry_point() {
        assert!(is_agent("/usr/bin/node /opt/omo.js"));
        assert!(is_agent("/bin/sh /tmp/omo"));
        assert!(is_agent("codex --resume"));
        assert!(!is_agent("echo omo"));
        assert!(!is_agent("/bin/sh -c omo"));
        assert!(!is_agent("ps -axo pid=,args="));
    }

    #[test]
    fn agent_identity_handles_windows_shaped_commands() {
        // The ConPTY path has no tcgetpgrp, so classification is its ONLY evidence:
        // a regression in separator, .exe or quote handling would silently disable
        // Windows detection with every Unix test still green.
        assert!(is_agent(r"C:\tools\codex.exe --resume"));
        assert!(is_agent(r"C:\tools\node.exe C:\agents\omo.js"));
        assert!(is_agent(r"bun.exe C:\a\claude.js"));
        assert!(is_agent("\"C:\\tools\\codex.exe\" --resume"));
        // Windows shells are not agents, and their arguments must not be promoted.
        assert!(!is_agent(r"C:\Windows\System32\cmd.exe"));
        assert!(!is_agent("cmd.exe /c omo"));
        assert!(!is_agent(
            r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe"
        ));

        assert!(is_shell("powershell.exe"));
        assert!(is_shell("pwsh.exe"));
        assert!(is_shell(r"C:\Windows\System32\cmd.exe"));
        assert!(!is_shell(r"C:\tools\codex.exe"));
    }

    #[test]
    fn a_foreground_label_names_the_program_and_a_runners_task() {
        for (command, label) in [
            ("-zsh", Some("zsh")),
            ("/usr/bin/vim src/main.rs", Some("vim")),
            ("bun run dev", Some("bun dev")),
            ("bun --bun vitest run", Some("bun vitest")),
            ("cargo test --lib -- daemon", Some("cargo test")),
            ("node /srv/app/server.js --port 3000", Some("node server")),
            (
                r#""C:\Program Files\nodejs\node.exe" app.js"#,
                Some("node app"),
            ),
            ("make", Some("make")),
            ("", None),
        ] {
            assert_eq!(program_label(command).as_deref(), label, "{command}");
        }
        let long = format!("{} x", "a".repeat(80));
        assert_eq!(
            program_label(&long).map(|label| label.chars().count()),
            Some(PROGRAM_LABEL_CHARS)
        );
    }

    #[test]
    fn executable_names_strip_the_suffix_whatever_its_casing() {
        // The pure helper every Windows classification rests on: a mixed-case `.EXE` has to
        // come off exactly as the lowercase one does, and the result stays a slice of the
        // token rather than an allocation on the per-tick path.
        assert_eq!(executable_name(r"C:\tools\Claude.EXE"), "Claude");
        assert_eq!(executable_name(r"C:\tools\claude.exe"), "claude");
        assert_eq!(
            executable_name(r#""C:\Program Files\Copilot.Exe""#),
            "Copilot"
        );
        assert_eq!(
            executable_name(r"C:\Windows\System32\Notepad.EXE"),
            "Notepad"
        );
        assert_eq!(executable_name("node.EXE"), "node");
        // The interpreter entry point is stripped the same way, so `OMO.JS` still names omo.
        assert_eq!(agent_name(r"C:\agents\OMO.JS"), "OMO");
        assert_eq!(agent_name(r"C:\agents\omo.js"), "omo");
    }

    #[test]
    fn agent_identity_ignores_windows_name_casing() {
        // Windows command lines and the `Win32_Process.Name` field carry whatever casing the
        // install used, so a case-sensitive suffix strip or name comparison silently disables
        // detection on those hosts while every Unix test stays green.
        assert!(is_agent(r"C:\tools\Claude.EXE --resume"));
        assert!(is_agent(r"C:\tools\CoDeX.eXe --resume"));
        assert!(is_agent(r"C:\Users\dev\AppData\Local\Programs\Copilot.Exe"));
        assert!(is_agent(r"C:\tools\NODE.EXE C:\agents\omo.js"));
        assert!(is_agent(r"C:\tools\NODE.EXE C:\agents\OMO.JS"));
        assert!(is_agent(r#""C:\Program Files\Claude\Claude.EXE" --resume"#));
        assert!(is_agent(
            r#""C:\Program Files\nodejs\NODE.EXE" "C:\agents\OMO.JS""#
        ));
        // An unrelated binary stays unrelated in either casing, and a mixed-case interpreter
        // running a non-agent entry point stays unobserved.
        assert!(!is_agent(r"C:\Windows\System32\Notepad.EXE"));
        assert!(!is_agent(r"C:\Windows\System32\notepad.exe"));
        assert!(!is_agent("Notepad.EXE"));
        assert!(!is_agent(r"C:\tools\NODE.EXE C:\Program Files\app\CLI.JS"));
    }

    #[test]
    fn agent_identity_reads_a_quoted_spaced_windows_command_line() {
        // A Windows command line is quote-delimited whenever an install path contains a space,
        // so the program is the leading quoted segment and not the first whitespace token
        // (`"C:\Program`, executable `Program`). A regression here leaves every agent pane on
        // such a host permanently unobserved while every Unix test stays green.
        assert!(is_agent(
            r#""C:\Program Files\nodejs\node.exe" "C:\agents\omo.js" --resume"#
        ));
        assert!(is_agent(
            r#""C:\Program Files\nodejs\node.exe" "C:\Program Files\agents\claude.js""#
        ));
        // A quoted interpreter running a non-agent entry point stays unobserved.
        assert!(!is_agent(
            r#""C:\Program Files\nodejs\node.exe" "C:\Program Files\app\cli.js""#
        ));
    }

    #[test]
    fn agent_identity_reads_unquoted_command_lines_and_bare_binaries() {
        assert!(is_agent("/usr/bin/node /opt/omo.js --inspect"));
        assert!(is_agent("codex"));
        assert!(!is_agent("/bin/zsh"));
        assert!(!is_agent("powershell.exe"));
    }

    #[test]
    fn agent_identity_covers_every_supported_agent_name() {
        for name in ["agy", "pi", "omp", "aider", "crush", "droid"] {
            assert!(is_agent(name), "{name}");
            assert!(
                is_agent(&format!("/usr/local/bin/{name} --resume")),
                "{name}"
            );
            assert!(is_agent(&format!("/usr/bin/node /opt/{name}.js")), "{name}");
        }
        assert!(is_agent(r"C:\Users\dev\.local\bin\agy.exe"));
    }

    #[test]
    fn agent_identity_reads_measured_launch_command_lines() {
        // Each argv below was read with `ps -axo args` while the agent ran.
        // aider: a console script under a versioned CPython.
        assert!(is_agent(
            "/Users/x/.local/share/uv/tools/aider-chat/bin/python3.12 /Users/x/.local/bin/aider"
        ));
        // pi: a node-shebang symlink in node_modules/.bin.
        assert!(is_agent("node /Users/x/proj/node_modules/.bin/pi"));
        // omo: the senpi bundle loaded with the omo-ai extension.
        assert!(is_agent(
            "/Users/x/.bun/bin/bun /Users/x/.bun/install/global/node_modules/@code-yeongyu/senpi/dist/bundle/cli.js --extension /Users/x/.bun/install/global/node_modules/omo-ai/plugin --session 01a15ec8"
        ));
        // A generic entry point outside a known package is not an agent.
        assert!(!is_agent("node --inspect /x/server.js"));
        assert!(!is_agent("node /x/app/dist/cli.js --port 3000"));
        assert!(!is_agent("/usr/bin/python3.12 /x/manage.py runserver"));
        assert!(!is_agent("node -e omo"));
    }

    #[test]
    fn agent_identity_reads_measured_parity_launch_argv() {
        // gjc: bun runs the bin symlink, whose basename is `gjc` (.omo-parity/facts/remote-gjc.md:18).
        assert!(is_agent(
            "bun /home/indo/.local/share/mise/installs/node/26.8.1/bin/gjc --model fakelocal/fake-model --tools ask,read,bash"
        ));
        // opencode: native Mach-O, fresh and resumed (.omo-parity/facts/local.md:171).
        assert!(is_agent("opencode"));
        assert!(is_agent("opencode -s ses_e9d6ab0a6ffe947zqzT8h7XHYX"));
        // cursor-agent: the launcher's `exec -a` keeps the symlink path as argv[0] while the
        // real executable is the bundled node (.omo-parity/facts/local-3.md:149-152).
        assert!(is_agent(
            "/Users/indo/.local/bin/cursor-agent --use-system-ca /Users/indo/.local/share/cursor-agent/versions/2026.10.19-6bbf2c4/index.js"
        ));
        assert!(is_agent(
            "/Users/indo/.local/bin/cursor-agent --use-system-ca /Users/indo/.local/share/cursor-agent/versions/2026.10.19-6bbf2c4/index.js --resume 9371cc0a-d5c0-4cca-bcae-cae24632e1b5"
        ));
        // grok: the ~/.grok/bin symlink, fresh and resumed (.omo-parity/facts/remote-grok.md:54-55).
        assert!(is_agent("/home/indo/.grok/bin/grok"));
        assert!(is_agent(
            "/home/indo/.grok/bin/grok --resume 01a16274-a688-7e73-b6fc-434bc7781be4"
        ));
        // kimi: the uv tool's python runs the ~/.local/bin/kimi script (.omo-parity/facts/local-2.md:212,216).
        assert!(is_agent(
            "/Users/indo/.local/share/uv/tools/kimi-cli/bin/python /Users/indo/.local/bin/kimi"
        ));
        assert!(is_agent(
            "/Users/indo/.local/share/uv/tools/kimi-cli/bin/python /Users/indo/.local/bin/kimi -S eca66b4f-a89b-4979-9f13-cbe3f35b5991"
        ));
        // cline: native binary, its resume form, and the hub-daemon child (.omo-parity/facts/local.md:107).
        assert!(is_agent("cline"));
        assert!(is_agent("cline --id 1792653433537_85evt"));
        assert!(is_agent(
            ".../@cline/cli-darwin-arm64/bin/cline --cline-hub-daemon --cwd <repo> --host 127.0.0.1 --port 25463 --pathname /hub"
        ));
        // droid: native ELF, argv[0] `droid` (.omo-parity/facts/remote-droid.md:41).
        assert!(is_agent("droid"));
    }

    #[test]
    fn foreground_agent_carries_the_name_discovery_uses() {
        // Re-explore-4 G2: the observer picks the discovery adapter by this name, so each
        // published family must come back under the id discovery and resume use.
        for (command, agent) in [
            // kimi: uv's python runs ~/.local/bin/kimi (local-2.md:212,216).
            ("/Users/indo/.local/share/uv/tools/kimi-cli/bin/python /Users/indo/.local/bin/kimi", "kimi"),
            ("/Users/indo/.local/share/uv/tools/kimi-cli/bin/python /Users/indo/.local/bin/kimi -S eca66b4f-a89b-4979-9f13-cbe3f35b5991", "kimi"),
            // copilot: the Mach-O binary itself (local-3.md:17, local.md:124).
            ("copilot", "copilot"),
            ("copilot --resume 5793c06c-5bee-4b34-883b-589051286cfd", "copilot"),
            (r"C:\Users\dev\AppData\Local\Programs\Copilot.Exe", "copilot"),
            // gjc: bun runs the bin symlink (remote-gjc.md:18).
            ("bun /home/indo/.local/share/mise/installs/node/26.8.1/bin/gjc --model fakelocal/fake-model", "gjc"),
            ("claude --resume id", "claude"),
            ("/home/indo/.grok/bin/grok", "grok"),
            ("bun /home/indo/.bun/bin/omp", "omp"),
            ("/Users/indo/.local/bin/agent --resume id", "cursor-agent"),
            ("/Users/x/.local/bin/agy", "antigravity"),
        ] {
            assert_eq!(agent_identity(command), Some(agent), "{command}");
        }
        assert_eq!(
            agent_identity("bun /g/node_modules/@code-yeongyu/senpi/dist/bundle/cli.js --extension /g/node_modules/omo-ai/plugin"),
            Some("omo")
        );
        assert_eq!(agent_identity("/bin/zsh"), None);
        assert_eq!(agent_identity("sh -c kimi"), None);
    }

    #[test]
    fn generic_entry_points_resolve_to_their_package_agent() {
        let senpi = "/g/node_modules/@code-yeongyu/senpi/dist/bundle/cli.js";
        assert_eq!(
            package_agent(&command_tokens(&format!(
                "bun {senpi} --extension /g/node_modules/omo-ai/plugin"
            ))),
            Some("omo")
        );
        assert_eq!(
            package_agent(&command_tokens(&format!("node {senpi}"))),
            Some("pi")
        );
        assert_eq!(
            package_agent(&command_tokens("node /g/node_modules/oh-my-pi/dist/cli.js")),
            Some("omp")
        );
        assert_eq!(
            package_agent(&command_tokens(
                r"node.exe C:\g\node_modules\omp\dist\index.js"
            )),
            Some("omp")
        );
        assert!(is_agent(&format!("node {senpi}")));
        assert!(is_agent("node /g/node_modules/oh-my-pi/dist/cli.js"));
        assert_eq!(
            package_agent(&command_tokens("node /x/app/dist/cli.js")),
            None
        );
    }

    #[test]
    fn unknown_and_unrelated_processes_do_not_release() {
        let mut observer = ProcessTransition::default();
        assert_eq!(observer.observe(Some(Foreground::Shell)), None);
        assert_eq!(
            observer.observe(Some(Foreground::Agent {
                pid: 42,
                agent: "omo"
            })),
            Some(AgentProcessEdge::Observed)
        );
        assert_eq!(observer.observe(None), None);
        assert_eq!(observer.observe(Some(Foreground::Other)), None);
        assert_eq!(
            observer.observe(Some(Foreground::Shell)),
            Some(AgentProcessEdge::Released),
            "an unknown or unrelated foreground must not consume the pending agent exit"
        );
    }

    #[test]
    fn an_agent_only_another_daemon_saw_is_released_by_its_shell_alone() {
        let shell = Some(Foreground::Shell);
        let claude = Some(Foreground::Agent {
            pid: 42,
            agent: "claude",
        });
        let mut left = ProcessTransition::handed_over("claude");
        assert_eq!(left.observe(None), None, "unknown is no evidence");
        assert_eq!(left.observe(shell), Some(AgentProcessEdge::Released));
        assert_eq!(left.observe(shell), None);
        assert_eq!(left.observe(claude), Some(AgentProcessEdge::Observed));

        // The agent runs inside tmux: the listing shows only the tmux client.
        let mut in_tmux = ProcessTransition::handed_over("claude");
        for _ in 0..=OTHER_RELEASE_LISTINGS {
            assert_eq!(in_tmux.observe(Some(Foreground::Other)), None);
        }
        assert!(!in_tmux.holds_agent(), "no listing showed it");
        assert_eq!(in_tmux.observe(shell), Some(AgentProcessEdge::Released));

        // Once a listing here showed the agent, it is followed like any other.
        let mut running = ProcessTransition::handed_over("claude");
        assert_eq!(running.observe(claude), Some(AgentProcessEdge::Observed));
        assert!(running.holds_agent());
        assert_eq!(running.observe(Some(Foreground::Other)), None);
        assert_eq!(
            running.observe(Some(Foreground::Other)),
            Some(AgentProcessEdge::Released)
        );
        assert!(!running.holds_agent());
        assert_eq!(running.observe(shell), None);
    }

    #[test]
    fn agent_exit_through_an_unrelated_command_still_releases() {
        // `omo && ls` and `omo; git status` are ordinary usage: the agent exits, the shell runs
        // the next command, and only then prompts. Requiring an immediate agent -> shell edge
        // silently drops the exit and the pane stays "working" with no agent alive.
        let mut observer = ProcessTransition::default();
        assert_eq!(
            observer.observe(Some(Foreground::Agent {
                pid: 42,
                agent: "omo"
            })),
            Some(AgentProcessEdge::Observed)
        );
        assert_eq!(observer.observe(Some(Foreground::Other)), None);
        assert_eq!(
            observer.observe(Some(Foreground::Shell)),
            Some(AgentProcessEdge::Released)
        );
        assert_eq!(
            observer.observe(Some(Foreground::Shell)),
            None,
            "one release per exit"
        );
    }

    #[test]
    fn keyboard_modes_reset_only_after_a_program_held_the_terminal() {
        let mut modes = KeyboardModeTransition::default();
        assert_eq!(
            modes.observe(Some(Foreground::Shell)),
            None,
            "a prompt that was never taken over has nothing to restore"
        );
        assert_eq!(
            modes.observe(Some(Foreground::Other)),
            None,
            "the program's own exit is not observable while it still holds the terminal"
        );
        assert_eq!(
            modes.observe(Some(Foreground::Shell)),
            Some(KeyboardModeEdge::ProgramExited),
            "the shell owns the terminal again, so the program that held it is gone"
        );
        assert_eq!(
            modes.observe(Some(Foreground::Shell)),
            None,
            "one restore per program"
        );
    }

    #[test]
    fn keyboard_modes_reset_after_an_agent_exits() {
        let mut modes = KeyboardModeTransition::default();
        assert_eq!(
            modes.observe(Some(Foreground::Agent {
                pid: 42,
                agent: "omo"
            })),
            None
        );
        assert_eq!(
            modes.observe(Some(Foreground::Shell)),
            Some(KeyboardModeEdge::ProgramExited)
        );
    }

    #[test]
    fn a_background_child_does_not_suppress_the_restore() {
        // A pane that once backgrounded anything keeps `shell_alone` false for the rest of its
        // life, so the restore must not depend on it: otherwise the exact panes most likely to
        // be running killed programs would never be repaired.
        let mut modes = KeyboardModeTransition::default();
        assert_eq!(modes.observe(Some(Foreground::Other)), None);
        assert_eq!(
            modes.observe(Some(Foreground::Shell)),
            Some(KeyboardModeEdge::ProgramExited)
        );
    }

    #[test]
    fn unknown_ownership_neither_arms_nor_fires_the_restore() {
        let mut modes = KeyboardModeTransition::default();
        assert_eq!(modes.observe(None), None);
        assert_eq!(
            modes.observe(Some(Foreground::Shell)),
            None,
            "an unreadable process listing is not evidence that a program ran"
        );
        assert_eq!(modes.observe(Some(Foreground::Other)), None);
        assert_eq!(
            modes.observe(None),
            None,
            "a failed sample must not consume the pending restore"
        );
        assert_eq!(
            modes.observe(Some(Foreground::Shell)),
            Some(KeyboardModeEdge::ProgramExited)
        );
    }

    #[test]
    fn failed_publish_does_not_consume_keyboard_mode_reset_edge() {
        let mut modes = KeyboardModeTransition::default();
        assert!(!modes.observe_and_publish(Some(Foreground::Other), |_| {
            panic!("running program must not publish a reset")
        }));
        assert!(
            !modes.observe_and_publish(Some(Foreground::Shell), |_| false),
            "a rejected publish (e.g. frozen handover hub) must report false"
        );
        assert!(
            modes.observe_and_publish(Some(Foreground::Shell), |_| true),
            "the next shell sample after unfreeze must still receive the reset edge"
        );
        assert!(
            !modes.observe_and_publish(Some(Foreground::Shell), |_| {
                panic!("consumed edge must not fire a second time")
            }),
            "once published, subsequent shell samples must not re-fire"
        );
    }

    #[test]
    fn adopted_session_resets_keyboard_modes_once_on_first_shell_sample() {
        let mut modes = KeyboardModeTransition::adopted();
        assert!(
            modes.observe_and_publish(Some(Foreground::Shell), |_| true),
            "first shell sample on an adopted session must publish the reset once"
        );
        assert!(
            !modes.observe_and_publish(Some(Foreground::Shell), |_| {
                panic!("adopted reset must only fire once")
            })
        );
    }

    #[test]
    fn the_restore_disables_every_mode_a_killed_program_leaves_enabled() {
        // Property, not a copy of the literal: each mode a full-screen program enables and a
        // shell never re-asserts must have its documented "off" present.
        assert!(
            KEYBOARD_MODE_RESET.windows(5).any(|w| w == b"\x1b[<8u"),
            "the kitty keyboard protocol stack must be popped to empty"
        );
        assert!(
            KEYBOARD_MODE_RESET.windows(7).any(|w| w == b"\x1b[>4;0m"),
            "modifyOtherKeys must be reset"
        );
    }

    #[test]
    fn the_restore_leaves_paste_guarding_to_the_shell() {
        // A shell re-asserts bracketed paste at every prompt, so clearing it here would race
        // that announcement: the shell would still believe a multi-line paste arrives guarded
        // while the terminal has already stopped wrapping it, executing each line.
        assert!(
            !KEYBOARD_MODE_RESET.windows(7).any(|w| w == b"\x1b[?2004"),
            "bracketed paste must not be touched by the restore"
        );
    }

    #[test]
    fn the_restore_leaves_the_screen_and_scrollback_intact() {
        // The user is still reading the pane when a program dies, so the restore must be a mode
        // change only: no RIS, no erase-in-display, no alternate-screen switch.
        assert!(
            !KEYBOARD_MODE_RESET
                .windows(2)
                .any(|w| w == b"\x1bc".as_slice()),
            "a full reset would erase the screen and scrollback"
        );
        assert!(
            !KEYBOARD_MODE_RESET.contains(&b'J'),
            "erase-in-display would destroy output the user still needs"
        );
        assert!(
            !KEYBOARD_MODE_RESET.contains(&b'H') && !KEYBOARD_MODE_RESET.contains(&b'f'),
            "moving the cursor would corrupt the prompt the shell just drew"
        );
    }

    #[test]
    fn a_new_agent_after_a_release_is_reported_as_fresh_evidence() {
        // Screen inference is disarmed while the daemon owns the release; the next agent launch
        // is what re-arms it, so the edge has to be observable.
        let mut observer = ProcessTransition::default();
        assert_eq!(
            observer.observe(Some(Foreground::Agent {
                pid: 7,
                agent: "omo"
            })),
            Some(AgentProcessEdge::Observed)
        );
        assert_eq!(
            observer.observe(Some(Foreground::Agent {
                pid: 7,
                agent: "omo"
            })),
            None,
            "a still-running agent is not a new edge"
        );
        assert_eq!(
            observer.observe(Some(Foreground::Shell)),
            Some(AgentProcessEdge::Released)
        );
        assert_eq!(
            observer.observe(Some(Foreground::Agent {
                pid: 9,
                agent: "omo"
            })),
            Some(AgentProcessEdge::Observed)
        );
    }

    #[test]
    fn a_different_agent_taking_the_pane_is_a_replacement() {
        let mut observer = ProcessTransition::default();
        assert_eq!(
            observer.observe(Some(Foreground::Agent {
                pid: 7,
                agent: "claude"
            })),
            Some(AgentProcessEdge::Observed)
        );
        // `claude; codex` ran faster than a listing could see the prompt.
        assert_eq!(
            observer.observe(Some(Foreground::Agent {
                pid: 9,
                agent: "codex"
            })),
            Some(AgentProcessEdge::Replaced)
        );
        assert_eq!(
            observer.observe(Some(Foreground::Agent {
                pid: 9,
                agent: "codex"
            })),
            None
        );
        // A restarted agent of the same family is not a new identity.
        assert_eq!(
            observer.observe(Some(Foreground::Agent {
                pid: 11,
                agent: "codex"
            })),
            None
        );
        // Launcher aliases and the omo/maho split are one family.
        let mut cursor = ProcessTransition::default();
        cursor.observe(Some(Foreground::Agent {
            pid: 1,
            agent: "cursor-agent",
        }));
        assert_eq!(
            cursor.observe(Some(Foreground::Agent {
                pid: 1,
                agent: "cursor"
            })),
            None
        );
        let mut mhc = ProcessTransition::default();
        mhc.observe(Some(Foreground::Agent {
            pid: 1,
            agent: "omo",
        }));
        assert_eq!(
            mhc.observe(Some(Foreground::Agent {
                pid: 1,
                agent: "maho"
            })),
            None
        );
    }

    #[test]
    fn a_program_that_keeps_the_terminal_after_an_agent_releases_it() {
        // `claude` quit and `npm run dev` took the pane: no prompt ever shows, so waiting for the
        // shell pinned the pane to the exited agent forever.
        let mut observer = ProcessTransition::default();
        observer.observe(Some(Foreground::Agent {
            pid: 7,
            agent: "claude",
        }));
        assert_eq!(
            observer.observe(Some(Foreground::Other)),
            None,
            "one listing is a gap"
        );
        assert_eq!(
            observer.observe(Some(Foreground::Other)),
            Some(AgentProcessEdge::Released)
        );
        assert_eq!(observer.observe(Some(Foreground::Other)), None);
        assert_eq!(observer.observe(Some(Foreground::Shell)), None);
        // An agent between two Other listings resets the streak.
        observer.observe(Some(Foreground::Agent {
            pid: 8,
            agent: "claude",
        }));
        observer.observe(Some(Foreground::Other));
        observer.observe(Some(Foreground::Agent {
            pid: 8,
            agent: "claude",
        }));
        assert_eq!(observer.observe(Some(Foreground::Other)), None);
    }

    #[test]
    fn the_foreground_agent_names_the_pane_over_a_suspended_one() {
        // (pid, parent, in foreground group, name); 5 is the shell.
        let no_parents = |_pid: u32| None;
        let suspended_then_running = [
            (Some(10), Some(5), false, "claude"),
            (Some(20), Some(5), true, "codex"),
        ];
        assert_eq!(
            pick_agent(&suspended_then_running, no_parents),
            Some((Some(20), "codex"))
        );
        // A hosted child listed before its host still names the host.
        let child_first = [
            (Some(31), Some(30), true, "codex"),
            (Some(30), Some(5), true, "omo"),
        ];
        assert_eq!(
            pick_agent(&child_first, no_parents),
            Some((Some(30), "omo"))
        );
        // Through an intermediate shell, and even when the hosted agent holds the terminal in a
        // group of its own while the engine does not.
        let hosted_via_shell = [
            (Some(41), Some(40), true, "codex"),
            (Some(30), Some(5), false, "omo"),
        ];
        let table = |pid: u32| match pid {
            40 => Some(30),
            30 => Some(5),
            5 => Some(1),
            _ => None,
        };
        assert_eq!(
            pick_agent(&hosted_via_shell, table),
            Some((Some(30), "omo"))
        );
        assert_eq!(pick_agent(&[], no_parents), None);
        // Only background agents: the suspended one still holds the pane.
        assert_eq!(
            pick_agent(&[(Some(10), Some(5), false, "claude")], no_parents),
            Some((Some(10), "claude"))
        );
    }

    #[test]
    fn a_reporter_never_sampled_as_an_agent_has_no_release_edge() {
        // The live E2E gap: the reporter lived shorter than one tick (or was no agent), so the
        // observer only ever saw the shell. No Released edge exists; ProtocolReporters covers it.
        let mut observer = ProcessTransition::default();
        assert_eq!(observer.observe(Some(Foreground::Shell)), None);
        assert_eq!(observer.observe(Some(Foreground::Other)), None);
        assert_eq!(observer.observe(Some(Foreground::Shell)), None);
    }

    /// [`ProtocolReporters::foreground_returned`] for any observation; true when nothing is
    /// released.
    fn kept(
        reporters: &ProtocolReporters,
        session_id: &str,
        current: Option<Foreground>,
        group: Option<u32>,
        alone_after: Option<u64>,
        live: Option<u32>,
    ) -> bool {
        reporters
            .foreground_returned(session_id, current, group, alone_after, || live)
            .is_none()
    }

    /// [`ProtocolReporters::foreground_returned`] for a Shell observation of session `s`.
    fn shell_back(
        reporters: &ProtocolReporters,
        group: Option<u32>,
        alone_after: Option<u64>,
        live: Option<u32>,
    ) -> bool {
        reporters
            .foreground_returned("s", Some(Foreground::Shell), group, alone_after, || live)
            .is_some()
    }

    #[test]
    fn the_shell_regaining_the_foreground_from_a_reporter_releases_once() {
        let reporters = ProtocolReporters::default();
        reporters.reported("s", 1, true, Some(200));
        assert!(shell_back(&reporters, Some(100), None, Some(100)));
        assert!(
            !shell_back(&reporters, Some(100), Some(1), Some(100)),
            "one release per report"
        );
        assert!(
            kept(
                &reporters,
                "other",
                Some(Foreground::Shell),
                Some(100),
                Some(1),
                Some(100)
            ),
            "a session that never reported has nothing to release"
        );
    }

    #[test]
    fn a_reporter_still_in_the_foreground_keeps_its_records() {
        let reporters = ProtocolReporters::default();
        reporters.reported("s", 1, true, Some(200));
        let live = Some(200);
        assert!(kept(
            &reporters,
            "s",
            Some(Foreground::Other),
            Some(200),
            None,
            live
        ));
        let agent = Foreground::Agent {
            pid: 200,
            agent: "claude",
        };
        assert!(kept(&reporters, "s", Some(agent), Some(200), None, live));
        assert!(
            kept(&reporters, "s", None, Some(100), Some(1), live),
            "unknown is no evidence"
        );
        assert!(!shell_back(&reporters, None, None, Some(200)));
        // The shell was observed, but the reporter took the foreground again since: not gone.
        assert!(!shell_back(&reporters, Some(100), Some(1), Some(200)));
        assert!(
            shell_back(&reporters, Some(100), None, Some(100)),
            "none of the above consumed the pending release"
        );
    }

    /// Review N2: a report from the shell's own group is the shell's (a builtin, or a sourced
    /// function such as a `read` prompt that reported `blocked`). The shell is alive, so neither
    /// its prompt nor a listing showing it alone is evidence that the writer left.
    #[test]
    fn a_report_from_the_shell_itself_or_a_settled_record_is_not_released() {
        let reporters = ProtocolReporters::default();
        reporters.reported("s", 1, true, Some(100));
        assert!(!shell_back(&reporters, Some(100), None, Some(100)));
        assert!(
            !shell_back(
                &reporters,
                Some(100),
                Some(reporters.newest("s")),
                Some(100)
            ),
            "a lone shell is still the shell that reported"
        );
        // done/error (or a clear) stay until acknowledged, so there is nothing to release.
        reporters.reported("s", 2, true, Some(200));
        reporters.reported("s", 3, false, Some(200));
        assert!(!shell_back(&reporters, Some(100), Some(3), Some(100)));
        // An unknown reporter group is no group evidence either.
        reporters.reported("s", 4, true, None);
        assert!(!shell_back(&reporters, Some(100), None, Some(100)));
        reporters.reported("gone", 5, true, Some(200));
        reporters.retain(|id| id != "gone");
        assert!(kept(
            &reporters,
            "gone",
            Some(Foreground::Shell),
            Some(100),
            Some(5),
            Some(100)
        ));
    }

    /// Finding 3: reporter bookkeeping receives changes outside the mirror lock. A stale clear
    /// arriving after a newer transient report must not erase the reporter's group, and a stale
    /// report must not revive a group a release already consumed.
    #[test]
    fn reporter_groups_keep_the_newest_change_when_published_out_of_order() {
        let reporters = ProtocolReporters::default();
        reporters.reported("s", 7, true, Some(200));
        reporters.reported("s", 6, false, None);
        assert!(
            shell_back(&reporters, Some(100), None, Some(100)),
            "the newer transient report's group survived the stale clear"
        );
        reporters.reported("s", 7, true, Some(200));
        reporters.reported("s", 5, true, Some(300));
        assert!(
            !shell_back(&reporters, Some(100), Some(7), Some(100)),
            "a release is not re-armed by a change it already superseded"
        );
        reporters.reported("s", 8, true, Some(300));
        assert!(shell_back(&reporters, Some(100), None, Some(100)));
    }

    /// A report whose group is unknown (its marker could not be read when it was published)
    /// cannot be told apart from the shell while the shell's group is in front, so only a
    /// lone-shell listing taken without a group (ConPTY) can end it.
    #[test]
    fn a_report_without_attribution_is_released_only_by_a_lone_shell_without_a_group() {
        let reporters = ProtocolReporters::default();
        reporters.reported("s", 3, true, None);
        let requested = reporters.newest("s");
        assert_eq!(requested, 3);
        assert!(
            !shell_back(&reporters, Some(100), Some(requested), Some(100)),
            "with the shell's group in front, the writer may be the shell itself"
        );
        assert!(
            !shell_back(&reporters, None, None, None),
            "the shell in front with a child left is no exit evidence"
        );
        assert!(
            kept(
                &reporters,
                "s",
                Some(Foreground::Other),
                None,
                Some(requested),
                None
            ),
            "only a Shell observation carries the shell-alone evidence"
        );
        assert!(
            kept(&reporters, "s", None, None, Some(requested), None),
            "unknown ownership is never an exit"
        );
        let shell = Some(Foreground::Shell);
        assert_eq!(
            reporters.foreground_returned("s", shell, None, Some(requested), || None),
            Some(requested)
        );
        assert!(
            !shell_back(&reporters, None, Some(requested), None),
            "one release per report"
        );
        // done/error is sticky: a lone shell never drops a settled record.
        reporters.reported("s", 4, false, None);
        assert!(!shell_back(&reporters, None, Some(4), None));
    }

    /// Review N3: the release carries the bound the mirror may drop through. A lone-shell
    /// listing covers what was applied before it was requested; a group edge covers the report.
    #[test]
    fn a_release_reports_the_newest_revision_its_evidence_covers() {
        let reporters = ProtocolReporters::default();
        reporters.reported("s", 4, true, Some(200));
        let shell = Some(Foreground::Shell);
        let edge = reporters.foreground_returned("s", shell, Some(100), None, || Some(100));
        assert_eq!(edge, Some(4));
        reporters.reported("s", 9, true, None);
        assert_eq!(
            reporters.foreground_returned("s", shell, None, Some(9), || None),
            Some(9)
        );
    }

    /// ConPTY has no process group, so the report carries none and neither does the observation.
    /// The shell with no descendant in a listing requested after the report still ends it.
    #[test]
    fn a_windows_reporter_without_a_group_is_released_by_a_lone_shell() {
        let reporters = ProtocolReporters::default();
        reporters.reported("s", 1, true, None);
        assert!(
            !shell_back(&reporters, None, None, None),
            "no group and no shell-alone listing is no evidence"
        );
        assert!(
            kept(
                &reporters,
                "s",
                Some(Foreground::Other),
                None,
                Some(1),
                None
            ),
            "a descendant still running keeps the report"
        );
        let requested = reporters.newest("s");
        assert!(shell_back(&reporters, None, Some(requested), None));
        // The next report is pending again, and only a listing requested after it releases it.
        reporters.reported("s", 2, true, None);
        assert!(!shell_back(&reporters, None, Some(requested), None));
        assert!(shell_back(
            &reporters,
            None,
            Some(reporters.newest("s")),
            None
        ));
    }

    /// The listing is taken off the observer's lock. A program that starts, reports and is
    /// published after the listing was requested is not in that listing, so the stale lone-shell
    /// evidence must not release its fresh report. Only an unattributed report (ConPTY) can be
    /// released by a lone shell at all; a report from the shell's own group never is.
    #[test]
    fn a_stale_lone_shell_listing_never_releases_a_report_published_after_it() {
        let reporters = ProtocolReporters::default();
        reporters.reported("s", 1, true, None);
        let requested = reporters.newest("s");
        // The listing is in flight; a new program reports in the meantime.
        reporters.reported("s", 2, true, None);
        assert!(
            !shell_back(&reporters, None, Some(requested), None),
            "a listing requested before revision 2 cannot prove its program gone"
        );
        // A stale change arriving late changes nothing either.
        reporters.reported("s", 1, true, None);
        assert!(!shell_back(&reporters, None, Some(requested), None));
        assert!(shell_back(
            &reporters,
            None,
            Some(reporters.newest("s")),
            None
        ));
        // A report from the shell's own group is never released by a lone shell, fresh or not.
        let reporters = ProtocolReporters::default();
        reporters.reported("s", 1, true, Some(100));
        assert!(!shell_back(
            &reporters,
            Some(100),
            Some(reporters.newest("s")),
            Some(100)
        ));
        // With a group, a reporter that took the foreground after the listing also blocks it.
        let reporters = ProtocolReporters::default();
        reporters.reported("s", 1, true, Some(100));
        assert!(!shell_back(&reporters, Some(100), Some(1), Some(200)));
    }

    /// A short-lived reporter that exits before its bytes are parsed is attributed to the
    /// shell's group. The observer sampled its group before the report, so once a listing
    /// requested after the report shows the shell alone, the child is proven gone.
    #[test]
    fn a_report_attributed_to_the_shell_after_its_child_exited_is_released_by_a_lone_shell() {
        let reporters = ProtocolReporters::default();
        reporters.sampled("s", Some(100));
        assert!(
            !shell_back(&reporters, Some(100), None, Some(100)),
            "nothing pending yet"
        );
        // The child's group held the foreground; it reported and exited before the parse.
        reporters.sampled("s", Some(200));
        reporters.reported("s", 1, true, Some(100));
        assert!(
            !shell_back(&reporters, Some(100), None, Some(100)),
            "the shell's prompt alone is no evidence"
        );
        assert!(
            !shell_back(&reporters, Some(100), Some(1), Some(200)),
            "a program that took the foreground since blocks the release"
        );
        assert_eq!(
            reporters.foreground_returned(
                "s",
                Some(Foreground::Shell),
                Some(100),
                Some(reporters.newest("s")),
                || Some(100),
            ),
            Some(1)
        );
        assert!(
            !shell_back(&reporters, Some(100), Some(1), Some(100)),
            "one release per report"
        );
        // An unreadable group at publish after a child's hand-back is the child's too.
        reporters.sampled("s", Some(300));
        reporters.reported("s", 2, true, None);
        assert!(shell_back(&reporters, Some(100), Some(2), Some(100)));
    }

    /// A shell builtin (or a sourced `read` prompt) reports with no other group sampled since
    /// the previous sample: the shell that wrote it is alive, so a lone shell never releases it.
    #[test]
    fn a_shell_builtin_report_without_an_intervening_child_is_not_released() {
        let reporters = ProtocolReporters::default();
        reporters.sampled("s", Some(100));
        assert!(!shell_back(&reporters, Some(100), None, Some(100)));
        reporters.reported("s", 1, true, Some(100));
        assert!(!shell_back(
            &reporters,
            Some(100),
            Some(reporters.newest("s")),
            Some(100)
        ));
        // A child ran and was sampled, then handed back and was sampled gone before the report.
        reporters.sampled("s", Some(200));
        reporters.sampled("s", Some(100));
        reporters.reported("s", 2, true, Some(100));
        assert!(!shell_back(&reporters, Some(100), Some(2), Some(100)));
        reporters.reported("s", 3, true, None);
        assert!(
            !shell_back(&reporters, Some(100), Some(3), Some(100)),
            "an unreadable group with the shell sampled last is still the shell's"
        );
        // Before the shell's group is known, a foreign sample proves nothing.
        let reporters = ProtocolReporters::default();
        reporters.sampled("s", Some(200));
        reporters.reported("s", 1, true, Some(100));
        assert!(!shell_back(&reporters, Some(100), Some(1), Some(100)));
    }

    /// A transient record that changed no summary re-arms the released entry under its own
    /// revision, so a later listing releases it; one requested before it still does not, and the
    /// summary change of the same feed (same revision) changes nothing.
    #[test]
    fn a_transient_record_that_changed_no_summary_stays_pending() {
        let reporters = ProtocolReporters::default();
        reporters.reported("s", 1, true, None);
        assert!(shell_back(&reporters, None, Some(1), None));
        reporters.transient_applied("s", 2, None);
        assert!(
            !shell_back(&reporters, None, Some(1), None),
            "requested before revision 2"
        );
        assert!(shell_back(&reporters, None, Some(2), None));
        assert!(
            !shell_back(&reporters, None, Some(2), None),
            "released once"
        );
        // The feed's own summary change arrives after it and is ignored; a stale one too.
        reporters.transient_applied("s", 3, Some(200));
        reporters.reported("s", 3, false, None);
        reporters.transient_applied("s", 2, None);
        assert_eq!(reporters.newest("s"), 3);
        assert!(
            !shell_back(&reporters, Some(200), None, Some(200)),
            "still its group"
        );
        assert!(
            shell_back(&reporters, Some(100), None, Some(100)),
            "the group left"
        );
    }

    /// The observer tick captures the process listing once and classifies every live session
    /// against that one snapshot. Two panes with different foreground evidence are what prove
    /// the shared listing still answers per session; a single-session test cannot.
    #[cfg(unix)]
    #[tokio::test]
    async fn one_tick_snapshot_classifies_every_session() {
        use portable_pty::CommandBuilder;
        use std::sync::Arc;

        let (directory, script) = ferryx_foundation::blocking::run_blocking(|| {
            let directory = tempfile::tempdir().unwrap();
            let script = directory.path().join("omo");
            std::fs::write(&script, "printf 'AGENT_READY>'\nread answer\n").unwrap();
            Ok((directory, script))
        })
        .await
        .unwrap();
        let manager = crate::PtyManager::new();
        let mut agent_command = CommandBuilder::new("/bin/bash");
        agent_command.args(["--noprofile", "--norc", "-i"]);
        let (agent_id, mut agent_output) = manager.spawn(agent_command, 80, 24).unwrap();
        let agent = manager.get_session(&agent_id).unwrap();
        let mut shell_command = CommandBuilder::new("/bin/bash");
        shell_command.args(["--noprofile", "--norc", "-i"]);
        let (shell_id, mut shell_output) = manager.spawn(shell_command, 80, 24).unwrap();
        let shell = manager.get_session(&shell_id).unwrap();
        // Each marker is a protocol handshake, not a timing delay: the shell owns the
        // foreground exactly once it has printed its prompt. The marker is split in the
        // command so the echoed command line cannot match it before `stty` has run: while
        // `stty` runs it, not the shell, owns the foreground group, which a listing taken
        // before it forked does not contain.
        for (session, output) in [(&agent, &mut agent_output), (&shell, &mut shell_output)] {
            session
                .write_input(b"stty -echo; PS1='SHELL_''READY>'\n")
                .unwrap();
            output_until(output, "SHELL_READY>").await;
        }
        agent
            .write_input(format!("/bin/sh '{}'\n", script.display()).as_bytes())
            .unwrap();
        output_until(&mut agent_output, "AGENT_READY>").await;
        let snapshot =
            ferryx_foundation::blocking::run_blocking(|| Ok(capture_process_snapshot().unwrap()))
                .await
                .unwrap();
        let classify =
            |session: &Arc<crate::PtySession>| inspect_with_snapshot(session, &snapshot).unwrap();
        assert!(
            matches!(classify(&agent), Some(Foreground::Agent { .. })),
            "the tick's listing must still see the agent in front of its own pane"
        );
        assert_eq!(classify(&shell), Some(Foreground::Shell));
        // The same listing keeps serving the rest of the tick's sessions.
        assert!(matches!(classify(&agent), Some(Foreground::Agent { .. })));
        assert_eq!(classify(&shell), Some(Foreground::Shell));
        // Teardown exists only so no child outlives the test. Both sessions stay in the
        // manager's registry, so their output channels are not required to close: shut the
        // sessions down through the manager and drop the receivers without draining them.
        agent.write_input(b"exit\n").unwrap();
        shell.write_input(b"exit\n").unwrap();
        manager.close_session(&agent_id).await.unwrap();
        manager.close_session(&shell_id).await.unwrap();
        drop((agent_output, shell_output));
        drop(directory);
    }

    /// The native listing resolves the program a pane runs in front, without forking `ps`:
    /// `sleep 30` started from the pane's shell is listed as the leader of the pane's
    /// foreground group, under the shell, on the pane's terminal, with its full command line.
    /// Once it is interrupted the same pane classifies as its shell again.
    #[cfg(unix)]
    #[tokio::test]
    async fn the_native_listing_resolves_a_foreground_sleep_under_a_pty() {
        use portable_pty::CommandBuilder;
        use std::sync::Arc;
        let manager = crate::PtyManager::new();
        let mut command = CommandBuilder::new("/bin/bash");
        command.args(["--noprofile", "--norc", "-i"]);
        let (id, mut output) = manager.spawn(command, 80, 24).unwrap();
        let session = manager.get_session(&id).unwrap();
        let shell = session.pid().expect("shell pid");
        session
            .write_input(b"stty -echo; PS1='SHELL_''READY>'\n")
            .unwrap();
        output_until(&mut output, "SHELL_READY>").await;
        // The job prints its marker and then execs sleep in the same process, which already
        // leads the pane's foreground group. The marker is quoted for `sh`: a bare `>` would be
        // a redirection, and split so no echo of the command line can match it.
        session
            .write_input(b"/bin/sh -c 'printf \"SLEEP_\"\"GO>\"; exec sleep 30'\n")
            .unwrap();
        output_until(&mut output, "SLEEP_GO>").await;
        let group = session.foreground_process_group().unwrap().expect("group");
        assert_ne!(group, shell, "the job owns the pane");
        let pane = session
            .slave_tty_name()
            .as_deref()
            .and_then(listing::pane_tty)
            .expect("pane terminal");
        // The exec follows the marker by microseconds: re-list until it has happened. Each pass
        // is a fresh listing, so this waits for the state itself, bounded. Linux names the process
        // before its arguments can be read, so the exec is over only once they can. Which they
        // are is left to the assertions.
        let snapshot = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                let (snapshot, arguments) = ferryx_foundation::blocking::run_blocking(move || {
                    let snapshot = capture_process_snapshot().unwrap();
                    Ok((snapshot, listing::command_line(group)))
                })
                .await
                .unwrap();
                let execed = snapshot
                    .processes
                    .iter()
                    .any(|row| row.pid == Some(group) && row.name == "sleep");
                if execed && arguments.is_some() {
                    return snapshot;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("sleep leads the foreground group");
        let leader = snapshot
            .processes
            .iter()
            .find(|row| row.pid == Some(group))
            .unwrap();
        assert_eq!(leader.parent, Some(shell));
        assert_eq!(leader.pgid, Some(group));
        assert_eq!(leader.tty, Some(pane));
        assert_eq!(leader.name, "sleep");
        assert_eq!(leader.command(), "sleep 30");
        let observed = {
            let session = Arc::clone(&session);
            ferryx_foundation::blocking::run_blocking(move || {
                Ok(inspect_with_snapshot(&session, &snapshot).unwrap())
            })
            .await
            .unwrap()
        };
        assert_eq!(observed, Some(Foreground::Other));

        // The child exits: the pane falls back to its shell.
        session.write_input(b"\x03").unwrap();
        output_until(&mut output, "SHELL_READY>").await;
        let observed = {
            let session = Arc::clone(&session);
            ferryx_foundation::blocking::run_blocking(move || Ok(inspect(&session).unwrap()))
                .await
                .unwrap()
        };
        assert_eq!(observed, Some(Foreground::Shell));
        session.write_input(b"exit\n").unwrap();
        manager.close_session(&id).await.unwrap();
        drop(output);
    }
}
