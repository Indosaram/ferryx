//! Pure non-Tauri provider history root resolution, binary lookup, and process-table agent
//! discovery shared across the backend, daemon, and remote routes.

use ferryx_agent_detect::registry::{self, Discovery};
use ferryx_foundation::scoped_contracts::CanonicalProvider;
pub use ferryx_terminal::search_paths::{
    await_search_paths, login_path_unknown, prewarm_search_paths, resolve_binary,
    resolved_search_paths, search_paths,
};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet, VecDeque};
use std::env;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

fn is_valid_session_id(session_id: &str) -> bool {
    if session_id.is_empty() || session_id.len() > 128 {
        return false;
    }
    if session_id.contains('/') || session_id.contains('\\') || session_id.contains("..") {
        return false;
    }
    session_id
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// On-disk store root per provider, one entry for every `CanonicalProvider`, resolved against this
/// process's environment. See [`provider_history_roots_with_env`].
pub fn provider_history_roots(home: &Path) -> Vec<(CanonicalProvider, PathBuf)> {
    provider_history_roots_with_env(home, |key| std::env::var_os(key))
}

/// Store root per provider: the evidenced env override when it is set to an absolute path, else
/// the default measured in `.omo-parity/facts`. A provider whose CLI is not installed simply
/// yields a `ROOT_UNAVAILABLE` warning instead of an error. Only overrides with evidence are
/// honoured; the per-platform table is `.omo-parity/facts/store-roots-platforms-2026-10-23.md`.
pub fn provider_history_roots_with_env(
    home: &Path,
    get_env: impl Fn(&str) -> Option<OsString>,
) -> Vec<(CanonicalProvider, PathBuf)> {
    provider_history_roots_for(home, get_env, cfg!(windows))
}

/// One provider's store root from [`provider_history_roots_with_env`], so the remote readers
/// (`remote/reference_chat/history.rs`) resolve the same root the history dialog does.
pub fn history_root_for(
    home: &Path,
    provider: CanonicalProvider,
    get_env: impl Fn(&str) -> Option<OsString>,
) -> PathBuf {
    provider_history_roots_with_env(home, get_env)
        .into_iter()
        .find_map(|(candidate, root)| (candidate == provider).then_some(root))
        .expect("every CanonicalProvider has a history root")
}

fn provider_history_roots_for(
    home: &Path,
    get_env: impl Fn(&str) -> Option<OsString>,
    windows: bool,
) -> Vec<(CanonicalProvider, PathBuf)> {
    // A relative override would resolve against this process's cwd, not the agent's, so only an
    // absolute value counts (droid's own resolver refuses a relative FACTORY_HOME_OVERRIDE too).
    let env_dir = |key: &str| {
        get_env(key)
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
    };
    let share = home.join(".local").join("share");
    // XDG data home, honoured by opencode (its bundled xdg-basedir: `XDG_DATA_HOME||join(home,".local","share")`,
    // strings of the installed opencode 1.18 binary) and by crush (facts/remote-crush.md:110).
    let data_home = env_dir("XDG_DATA_HOME").unwrap_or_else(|| share.clone());
    vec![
        // CLAUDE_CONFIG_DIR replaces ~/.claude: installed claude 2.1.308 binary strings name "the
        // Claude Code config directory ($CLAUDE_CONFIG_DIR or ~/.claude)".
        (
            CanonicalProvider::Claude,
            env_dir("CLAUDE_CONFIG_DIR")
                .unwrap_or_else(|| home.join(".claude"))
                .join("projects"),
        ),
        // CODEX_HOME replaces ~/.codex: installed codex-cli 0.160.0 binary strings
        // "`$CODEX_HOME/config.toml` (normally `~/.codex/config.toml`)" and "CODEX_HOME sessions".
        (
            CanonicalProvider::Codex,
            env_dir("CODEX_HOME")
                .unwrap_or_else(|| home.join(".codex"))
                .join("sessions"),
        ),
        // OMO_CODING_AGENT_DIR is the omo agent dir; same precedent as dag/paths.rs:36 and
        // terminal/resume_cwd.rs:35.
        (
            CanonicalProvider::Omo,
            env_dir("OMO_CODING_AGENT_DIR")
                .unwrap_or_else(|| home.join(".omo").join("agent"))
                .join("sessions"),
        ),
        // SENPI_CODING_AGENT_SESSION_DIR names the session dir itself (explore/history.md:74);
        // SENPI_CODING_AGENT_DIR names the agent dir that holds sessions/ (facts/local-1.md:13).
        (
            CanonicalProvider::Pi,
            env_dir("SENPI_CODING_AGENT_SESSION_DIR").unwrap_or_else(|| {
                env_dir("SENPI_CODING_AGENT_DIR")
                    .unwrap_or_else(|| home.join(".senpi").join("agent"))
                    .join("sessions")
            }),
        ),
        // omp: PI_CODING_AGENT_DIR is the agent dir, sessions = <agentDir>/sessions
        // (facts/remote-omp.md:122). `--profile` is a per-launch flag, not visible here.
        (
            CanonicalProvider::Omp,
            env_dir("PI_CODING_AGENT_DIR")
                .unwrap_or_else(|| home.join(".omp").join("agent"))
                .join("sessions"),
        ),
        // gjc: GJC_CODING_AGENT_DIR is the agent dir (default ~/.gjc/agent, facts/gjc-raw/help-root.txt:154)
        // and sessions = agentSubdir(..., "sessions") under it (facts/remote-gjc.md:25). The XDG
        // profile layout is unmeasured (facts/remote-gjc.md:109) and not guessed.
        (
            CanonicalProvider::Gjc,
            env_dir("GJC_CODING_AGENT_DIR")
                .unwrap_or_else(|| home.join(".gjc").join("agent"))
                .join("sessions"),
        ),
        (
            CanonicalProvider::Antigravity,
            home.join(".gemini").join("antigravity-cli"),
        ),
        (CanonicalProvider::Opencode, data_home.join("opencode")),
        (
            CanonicalProvider::Copilot,
            home.join(".copilot").join("session-state"),
        ),
        (
            CanonicalProvider::Cursor,
            home.join(".cursor").join("chats"),
        ),
        (CanonicalProvider::Kimi, home.join(".kimi").join("sessions")),
        (
            CanonicalProvider::Cline,
            home.join(".cline").join("data").join("sessions"),
        ),
        // GROK_HOME replaces ~/.grok; sessions = $GROK_HOME/sessions (facts/remote-grok.md:154).
        (
            CanonicalProvider::Grok,
            env_dir("GROK_HOME")
                .unwrap_or_else(|| home.join(".grok"))
                .join("sessions"),
        ),
        // FACTORY_HOME_OVERRIDE replaces the home directory, and .factory/sessions is still
        // appended under it (explore/resume.md:130, the cited entire.io commit).
        (
            CanonicalProvider::Droid,
            env_dir("FACTORY_HOME_OVERRIDE")
                .unwrap_or_else(|| home.to_path_buf())
                .join(".factory")
                .join("sessions"),
        ),
        // crush global data: $CRUSH_GLOBAL_DATA, else $XDG_DATA_HOME/crush, else Windows
        // %LOCALAPPDATA%\crush, else ~/.local/share/crush (facts/remote-crush.md:110).
        (
            CanonicalProvider::Crush,
            env_dir("CRUSH_GLOBAL_DATA").unwrap_or_else(|| {
                if let Some(xdg) = env_dir("XDG_DATA_HOME") {
                    xdg.join("crush")
                } else if let Some(local) = env_dir("LOCALAPPDATA").filter(|_| windows) {
                    local.join("crush")
                } else {
                    share.join("crush")
                }
            }),
        ),
    ]
}
/// Whether an agent's program is on this computer, as [`detect_agents`] finds it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentPresence {
    Found,
    Missing,
    /// Not found, but the login shell's PATH is not known, so a pane's shell may still find it.
    Unknown,
}

/// [`detect_agents`] for one program, telling a sure miss from one the search could not settle.
/// Blocks on the login shell the first time; call it off the async runtime.
pub fn agent_presence(name: &str) -> AgentPresence {
    presence(
        resolve_binary(name.trim(), search_paths()).is_some(),
        login_path_unknown(),
    )
}

fn presence(found: bool, login_path_unknown: bool) -> AgentPresence {
    match (found, login_path_unknown) {
        (true, _) => AgentPresence::Found,
        (false, false) => AgentPresence::Missing,
        (false, true) => AgentPresence::Unknown,
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentDetection {
    pub name: String,
    pub available: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
}

/// Where a discovered provider id came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiscoverySource {
    /// A file the process holds open, or (omo) its environment: it follows the live conversation.
    Live,
    /// The launch argv only. It cannot follow a conversation the agent switched to after launch
    /// (`/clear`, `/new`, an in-TUI `/resume`), so it must not veto a different reported id.
    LaunchArgv,
    /// Store or cache lookup by CWD when no process-bound handle or launch argv names a session.
    /// Useful as a last-resort local fallback, never as a process-bound veto or machine proof.
    CwdFallback,
}

/// The provider session id of the agent running under `root_pid`, and where it came from.
pub fn discover_agent_session(
    root_pid: u32,
    agent_type: &str,
) -> Option<(String, DiscoverySource)> {
    let requested = agent_type.trim().to_ascii_lowercase();
    let normalized = if requested == "cursor-agent" {
        "cursor"
    } else {
        requested.as_str()
    };
    // Which agents Ferryx tracks, and how each one keeps its session, is one table
    // (agent_detect::registry); this reader only applies it.
    if !ferryx_agent_detect::registry::is_known(normalized) {
        return None;
    }

    let entries = process_table_entries();
    let agent_pid = entries
        .as_deref()
        .and_then(|index| descendant_agent_pid(index.entries(), root_pid, normalized));
    // A resumed grok, droid, cline, crush, kimi, copilot or gjc names its session in its own argv, which binds the id
    // to this pane's process. The open-file walk stays first because it follows a conversation the
    // agent switched to after launch, which the launch argv cannot.
    let resumed_id = |pid: u32| {
        let args = entries.as_deref()?.args_of(pid)?;
        resume_id_from_args(normalized, args).map(|id| (id, DiscoverySource::LaunchArgv))
    };
    let live = |id: Option<String>| id.map(|id| (id, DiscoverySource::Live));
    let cwd_fallback = |id: Option<String>| id.map(|id| (id, DiscoverySource::CwdFallback));
    let strategy = ferryx_agent_detect::registry::discovery(normalized);
    match (strategy, agent_pid) {
        // A native mhc opens its transcript only for each append, so while it idles nothing but the
        // argv it was resumed with names the conversation.
        (Some(Discovery::EnvironmentThenOpenFiles), Some(pid)) => live(
            omo_session_id_from_environment(pid, normalized)
                .or_else(|| lsof_session_id(pid, normalized)),
        )
        .or_else(|| resumed_id(pid)),
        // Antigravity keeps `conversations/<uuid>.db` open while active and accepts
        // `--conversation <uuid>` in argv; check those process-bound sources before falling back
        // to the shared per-CWD `last_conversations.json` cache.
        (Some(Discovery::AntigravityStore), pid) => live(
            pid.and_then(|pid| lsof_session_id(pid, "antigravity"))
                .or_else(|| lsof_session_id(root_pid, "antigravity")),
        )
        .or_else(|| pid.and_then(resumed_id))
        .or_else(|| cwd_fallback(antigravity_last_conversation_id(pid, root_pid))),
        // Opencode stores all sessions in one shared SQLite DB, so a resumed process's
        // `--session`/`-s` argv is process-bound and takes priority over the per-CWD DB query.
        (Some(Discovery::OpencodeStore), pid) => pid
            .and_then(resumed_id)
            .or_else(|| cwd_fallback(opencode_session_id(pid, root_pid))),
        // Pi exposes PI_SESSION_FILE / open JSONL handle when live, `--session <path|id>` when
        // resumed, and newest-transcript-by-CWD only as a last resort.
        (Some(Discovery::PiStore), pid) => live(
            pid.and_then(|pid| {
                omo_session_id_from_environment(pid, "pi").or_else(|| lsof_session_id(pid, "pi"))
            })
            .or_else(|| lsof_session_id(root_pid, "pi")),
        )
        .or_else(|| pid.and_then(resumed_id))
        .or_else(|| cwd_fallback(pi_session_id_from_cwd(pid, root_pid))),
        (Some(Discovery::OpenFilesThenResumeArgv), Some(pid)) => {
            live(lsof_session_id(pid, normalized)).or_else(|| resumed_id(pid))
        }
        // crush keeps every session of a project in one `.crush/crush.db`, so no open file names
        // the session; only the resume argv does.
        (Some(Discovery::ResumeArgvOnly), Some(pid)) => resumed_id(pid),
        (Some(Discovery::ResumeArgvOnly), None) => None,
        // No agent pid in the tree is not proof of no session: the pane's own root process can
        // hold the store file, which is what this reader did before the table existed.
        (
            Some(Discovery::EnvironmentThenOpenFiles)
            | Some(Discovery::OpenFiles)
            | Some(Discovery::OpenFilesThenResumeArgv),
            None,
        ) => live(lsof_session_id(root_pid, normalized)),
        (Some(Discovery::OpenFiles), Some(pid)) => live(lsof_session_id(pid, normalized)),
        _ => None,
    }
}

/// The pane's owning agent, proved from the process table rather than from what the agent reports
/// about itself. `pty_pid` is the pane's own PTY process. Call from `run_blocking`: it reads the
/// process table.
pub fn prove_pane_owner(pty_pid: u32) -> ferryx_agent_detect::OwnerProof {
    match process_table_entries() {
        Some(index) => index.owner_proof(pty_pid),
        None => ferryx_agent_detect::OwnerProof::None,
    }
}

#[cfg(not(windows))]
fn process_table_entries_uncached() -> Option<Vec<(u32, u32, String)>> {
    let ps = resolve_tool("ps")?;
    let stdout = probe_stdout(
        "ps",
        ferryx_foundation::util::no_window_command(ps).args(["-axwwo", "pid=,ppid=,args="]),
    )?;
    String::from_utf8(stdout)
        .ok()
        .map(|stdout| parse_ps_entries(&stdout))
}

/// How long one `ps` / `powershell` sample answers later callers. `prove_pane_owner` and
/// `discover_agent_session` run back to back for the same pane, and each cold sample costs a
/// process spawn plus a full table parse.
const PROCESS_TABLE_CACHE_TTL: Duration = Duration::from_millis(500);

type ProcessTableIndex = ferryx_agent_detect::ProcessTreeIndex;
static PROCESS_TABLE_CACHE: Mutex<Option<(Instant, Arc<ProcessTableIndex>)>> = Mutex::new(None);

/// A shared, briefly cached, pre-indexed process table. The returned `Arc` lets every caller in
/// a burst share one sample and one `ProcessTreeIndex` without rebuilding hash maps per pane.
fn process_table_entries() -> Option<Arc<ProcessTableIndex>> {
    // Tests assert on exact `ps` / PowerShell behavior (and mutate the environment between
    // cases), so they always take a fresh sample instead of inheriting a sibling test's table.
    if cfg!(any(test, feature = "test-support")) {
        return process_table_entries_uncached()
            .map(|entries| Arc::new(ProcessTableIndex::from_entries(entries)));
    }
    // Scoped so the guard is released before the sample below re-locks it: `std::sync::Mutex` is
    // not reentrant, and a guard living across the refresh would deadlock the first caller.
    let cached = {
        let guard = PROCESS_TABLE_CACHE
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard
            .as_ref()
            .map(|(sampled_at, index)| (*sampled_at, Arc::clone(index)))
    };
    if let Some((sampled_at, index)) = cached {
        if sampled_at.elapsed() < PROCESS_TABLE_CACHE_TTL {
            return Some(index);
        }
    }
    let index = Arc::new(ProcessTableIndex::from_entries(
        process_table_entries_uncached()?,
    ));
    {
        let mut guard = PROCESS_TABLE_CACHE
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *guard = Some((Instant::now(), Arc::clone(&index)));
    }
    Some(index)
}

// Only the unix arm reads `ps`, so this parser is unix-only outside tests.
#[cfg(any(not(windows), test))]
fn parse_ps_entries(stdout: &str) -> Vec<(u32, u32, String)> {
    stdout
        .lines()
        .filter_map(|line| {
            let trimmed = line.trim_start();
            let pid_end = trimmed.find(char::is_whitespace)?;
            let pid = trimmed[..pid_end].parse().ok()?;
            let after_pid = trimmed[pid_end..].trim_start();
            let ppid_end = after_pid.find(char::is_whitespace)?;
            let ppid = after_pid[..ppid_end].parse().ok()?;
            let args = after_pid[ppid_end..].trim_start().to_string();
            Some((pid, ppid, args))
        })
        .collect()
}

// Windows has no `ps`, so the process table comes from PowerShell's CIM view of
// Win32_Process, which exposes the same (pid, ppid, command line) triple. A null
// CommandLine (protected or elevated processes) becomes an empty string so every
// entry keeps the tuple shape the tree walk expects.
#[cfg(windows)]
fn process_table_entries_uncached() -> Option<Vec<(u32, u32, String)>> {
    let powershell = resolve_tool("powershell")?;
    let stdout = probe_stdout(
        "powershell",
        ferryx_foundation::util::no_window_command(powershell).args([
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            POWERSHELL_PROCESS_TABLE_COMMAND,
        ]),
    )?;
    let stdout = match String::from_utf8(stdout) {
        Ok(stdout) => stdout,
        Err(error) => {
            tracing::debug!(%error, "agent session discovery: powershell output not utf-8");
            return None;
        }
    };
    let entries = parse_powershell_process_json(&stdout);
    if entries.is_none() {
        tracing::debug!("agent session discovery: powershell process table unparsable");
    }
    entries
}

// Pinning the console output encoding to UTF-8 keeps non-ASCII command lines
// intact across the pipe instead of arriving in the console code page.
#[cfg(windows)]
const POWERSHELL_PROCESS_TABLE_COMMAND: &str =
    "[Console]::OutputEncoding=[System.Text.Encoding]::UTF8; Get-CimInstance Win32_Process | \
     Select-Object ProcessId,ParentProcessId,Name,CommandLine | ConvertTo-Json -Compress";

// ConvertTo-Json emits an array for several processes but a bare object for a
// single one, so both shapes are accepted; anything else is not a table.
#[cfg(any(windows, test))]
fn parse_powershell_process_json(json_str: &str) -> Option<Vec<(u32, u32, String)>> {
    #[derive(serde::Deserialize)]
    struct WindowsProcessEntry {
        #[serde(rename = "ProcessId")]
        process_id: u32,
        #[serde(rename = "ParentProcessId")]
        parent_process_id: u32,
        #[serde(rename = "CommandLine", default)]
        command_line: Option<String>,
    }

    let entries: Vec<WindowsProcessEntry> = match serde_json::from_str(json_str) {
        Ok(entries) => entries,
        Err(_) => vec![serde_json::from_str(json_str).ok()?],
    };

    Some(
        entries
            .into_iter()
            .map(|entry| {
                (
                    entry.process_id,
                    entry.parent_process_id,
                    entry.command_line.unwrap_or_default(),
                )
            })
            .collect(),
    )
}

fn args_match_agent(agent_type: &str, args: &str) -> bool {
    let requested = agent_type.trim().to_ascii_lowercase();
    let normalized_agent = if requested == "cursor-agent" {
        "cursor"
    } else {
        requested.as_str()
    };
    // Every naming rule below comes from agent_detect::registry, so a new agent is one table entry
    // rather than another arm here.
    let Some(spec) = ferryx_agent_detect::registry::by_id(normalized_agent) else {
        return false;
    };
    let normalized_args = args.to_ascii_lowercase();
    let executable = if let Some(quoted) = args.trim_start().strip_prefix('"') {
        quoted.split('"').next().unwrap_or("")
    } else {
        args.split_whitespace().next().unwrap_or("")
    };
    let basename = executable
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(executable)
        .to_ascii_lowercase();
    // The detached `--cline-hub-daemon` serves sessions for other panes instead of running one.
    if spec
        .excluded_args
        .iter()
        .any(|excluded| normalized_args.contains(excluded))
    {
        return false;
    }
    let name_matches = spec
        .command_names
        .iter()
        // An argv-only name is a binary the agent's CLI shares with an unrelated program, so it
        // identifies the agent in a launch argv and nowhere else.
        .chain(spec.argv_only_names.iter())
        // A launcher variant is a binary that hosts this agent, so a pane still running the
        // pre-split launcher (an omo session on the mhc binary) stays discoverable.
        .chain(spec.launch_variants.iter().map(|(_, binary)| binary))
        .any(|name| *name == basename || *name == basename.trim_end_matches(".exe"));
    if name_matches {
        return true;
    }
    // A bundled entry script (`…/omo.js`, `…/gjc.js`, `…/pi-coding-agent`) names the agent even
    // when argv[0] is the interpreter or an npm shim.
    if spec
        .argv_markers
        .iter()
        .any(|marker| normalized_args.contains(marker))
    {
        return true;
    }
    // kimi is a uv console script (`…/kimi-cli/bin/python ~/.local/bin/kimi`, local-2.md:212) and
    // gjc a bun-shebang symlink (`bun …/bin/gjc`, remote-gjc.md:18): argv[0] is the interpreter
    // and the agent is the entry script that follows it.
    if !spec.interpreted_entry {
        return false;
    }
    let interpreter = basename.trim_end_matches(".exe");
    let is_interpreter = matches!(interpreter, "bun" | "node" | "python" | "python3")
        || (interpreter.starts_with("python3.")
            && interpreter[8..].bytes().all(|byte| byte.is_ascii_digit()));
    is_interpreter
        && args.split_whitespace().nth(1).is_some_and(|entry| {
            entry
                .rsplit(['/', '\\'])
                .next()
                .is_some_and(|name| name.eq_ignore_ascii_case(normalized_agent))
        })
}

/// The session a resumed agent was launched with, read from that agent's own argv: grok
/// `--resume <id>`, droid `--resume <id>` or `droid resume <id>`, cline `--id <id>`, crush
/// `--session/-s <id>`. Only ids in the provider's own shape are accepted, so a grok title or a
/// missing value is not an id.
fn resume_id_from_args(agent_type: &str, args: &str) -> Option<String> {
    resume_id_from_tokens(agent_type, &args.split_whitespace().collect::<Vec<_>>())
}

/// [`resume_id_from_args`] for an argv that is already split.
pub fn resume_id_from_tokens(agent_type: &str, tokens: &[&str]) -> Option<String> {
    // Each agent's resume flags and id shape are its registry entry's; the validators below are
    // shared by every agent that uses that shape.
    let flags = ferryx_agent_detect::registry::resume_flags(agent_type);
    if flags.is_empty() {
        return None;
    }
    let value = tokens
        .windows(2)
        .find(|pair| flags.contains(&pair[0]))
        .map(|pair| pair[1])
        .or_else(|| {
            tokens.iter().find_map(|token| {
                let (flag, value) = token.split_once('=')?;
                flags.contains(&flag).then_some(value)
            })
        })?;
    let valid = match ferryx_agent_detect::registry::session_id_shape(agent_type) {
        Some(registry::SessionIdShape::OmpPathOrUuid) => {
            return if is_valid_uuid(value) {
                Some(value.to_string())
            } else {
                extract_session_id_from_path(agent_type, value)
                    .or_else(|| extract_session_id_from_path("omp", value))
            };
        }
        Some(registry::SessionIdShape::ClineSession) => is_cline_session_id(value),
        Some(registry::SessionIdShape::CrushHashOrUuid) => {
            is_valid_uuid(value) || is_crush_session_hash(value)
        }
        // gjc ids are the 16-hex suffix of its store file (gjc_session_id_from_path).
        Some(registry::SessionIdShape::Hex16) => is_crush_session_hash(value),
        Some(registry::SessionIdShape::OpencodeSession) => is_valid_opencode_session_id(value),
        Some(registry::SessionIdShape::Uuid) | None => is_valid_uuid(value),
    };
    valid.then(|| value.to_string())
}

// crush prints and accepts the 16-hex XXH3 hash of the session UUID (`crush -s 7f7fbfa62dd136ec`)
// as well as the UUID itself. Hash prefixes also resolve, but only the full hash is accepted here.
fn is_crush_session_hash(id: &str) -> bool {
    id.len() == 16
        && id
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// For each `(root_pid, agent, id)`, whether the agent in the pane under `root_pid` was started
/// without `id` in its arguments, so whoever knows `id` learned it from the agent. False when the
/// arguments name it, when the agent has left the pane, and when no process can be read. Blocking.
pub fn ids_learned_after_launch(panes: &[(u32, String, String)]) -> Vec<bool> {
    let entries = process_table_entries();
    panes
        .iter()
        .map(|(root_pid, agent, id)| {
            entries
                .as_deref()
                .is_some_and(|index| learned_after_launch(index.entries(), *root_pid, agent, id))
        })
        .collect()
}

fn learned_after_launch(
    entries: &[(u32, u32, String)],
    root_pid: u32,
    agent_type: &str,
    id: &str,
) -> bool {
    let args_of = |pid: u32| {
        let (_, _, args) = entries.iter().find(|(entry_pid, _, _)| *entry_pid == pid)?;
        Some(args.as_str())
    };
    // A pane can run the agent as its root process, without a shell above it.
    descendant_agent_pid(entries, root_pid, agent_type)
        .and_then(args_of)
        .or_else(|| args_of(root_pid).filter(|args| args_match_agent(agent_type, args)))
        .is_some_and(|args| !args.contains(id))
}

/// The agent process beneath `root_pid` that holds the conversation.
///
/// The outermost match can be a launcher: `mhc` runs itself again with the same command line, twice,
/// and only the innermost process opens the session file. A child is followed only when its command
/// line is identical, so an agent's own subagents (same program, other arguments) are never taken
/// for the pane's conversation.
fn descendant_agent_pid(
    entries: &[(u32, u32, String)],
    root_pid: u32,
    agent_type: &str,
) -> Option<u32> {
    let mut children = HashMap::<u32, Vec<u32>>::new();
    let mut args_by_pid = HashMap::<u32, &str>::new();
    for (pid, ppid, args) in entries {
        children.entry(*ppid).or_default().push(*pid);
        args_by_pid.insert(*pid, args);
    }

    let mut queue = children
        .get(&root_pid)
        .into_iter()
        .flatten()
        .copied()
        .collect::<VecDeque<_>>();
    let mut visited = HashSet::from([root_pid]);
    while let Some(pid) = queue.pop_front() {
        if !visited.insert(pid) {
            continue;
        }
        if args_by_pid
            .get(&pid)
            .is_some_and(|args| args_match_agent(agent_type, args))
        {
            let mut innermost = pid;
            while let Some(relaunched) = children.get(&innermost).and_then(|candidates| {
                candidates.iter().copied().find(|child| {
                    args_by_pid.get(child) == args_by_pid.get(&innermost) && visited.insert(*child)
                })
            }) {
                innermost = relaunched;
            }
            return Some(innermost);
        }
        if let Some(descendants) = children.get(&pid) {
            queue.extend(descendants.iter().copied());
        }
    }
    None
}

fn omo_session_id_from_environment(pid: u32, agent_type: &str) -> Option<String> {
    process_environment_output(pid)
        .and_then(|stdout| session_id_from_env_output(agent_type, &stdout))
}

/// The omo conversation id of the agent running inside a Ferryx session, read from the process
/// table rather than from a report.
///
/// The daemon learns an agent's conversation only when the agent reports a state change, and a
/// daemon started by handover begins with none, so an agent that has been idle since keeps its
/// session unresolved. Ferryx puts `FERRYX_SESSION_ID` into every PTY environment, which makes it
/// an exact owner key; the conversation comes from the agent's `--session <id>` argument or its
/// `PI_SESSION_FILE`. Two different conversations under one session answer `None` rather than a
/// guess, since a wrong answer would show another agent's chat.
pub fn omo_session_id_for_ferryx_session(ferryx_session_id: &str) -> Option<String> {
    let table = process_environment_table()?;
    omo_session_id_in_table(&table, ferryx_session_id)
}

fn omo_session_id_in_table(table: &str, ferryx_session_id: &str) -> Option<String> {
    let owner = format!("FERRYX_SESSION_ID={ferryx_session_id}");
    let mut found: Option<String> = None;
    for line in table.lines() {
        let tokens: Vec<&str> = line.split_whitespace().collect();
        if !tokens.iter().any(|token| *token == owner) {
            continue;
        }
        let from_arg = tokens
            .windows(2)
            .find(|pair| pair[0] == "--session")
            .map(|pair| pair[1].to_string());
        let id = from_arg.or_else(|| session_id_from_env_output("omo", line));
        let Some(id) = id.filter(|id| is_valid_session_id(id)) else {
            continue;
        };
        match &found {
            Some(existing) if *existing != id => return None,
            _ => found = Some(id),
        }
    }
    found
}

/// The live Ferryx session whose agent is already running omo conversation `provider_id`.
///
/// `sessions` are the daemon's live local sessions as (Ferryx session id, PTY pid). The daemon
/// records a conversation claim only for agents it spawned as a resume, so an omo started by hand
/// in a shell, or carried over from an older daemon by handover, owns its conversation without a
/// claim. Reconnecting a pane to that conversation would then start a second agent on the same
/// transcript. This finds the owner from the process table: an omo process carrying one of these
/// `FERRYX_SESSION_ID`s whose `--session` argument or `PI_SESSION_FILE` names the conversation,
/// else a descendant of a session's PTY holding that conversation's transcript open. Two owners
/// answer `None` rather than a guess.
pub fn omo_conversation_owner(provider_id: &str, sessions: &[(String, u32)]) -> Option<String> {
    if sessions.is_empty() || !is_valid_session_id(provider_id) {
        return None;
    }
    let ids: HashSet<&str> = sessions.iter().map(|(id, _)| id.as_str()).collect();
    if let Some(owner) = process_environment_table()
        .and_then(|table| omo_conversation_owner_in_table(&table, provider_id, &ids))
    {
        return Some(owner);
    }
    omo_conversation_owner_by_open_files(provider_id, sessions)
}

fn omo_conversation_owner_in_table(
    table: &str,
    provider_id: &str,
    ids: &HashSet<&str>,
) -> Option<String> {
    let mut owner: Option<&str> = None;
    for line in table.lines() {
        let tokens: Vec<&str> = line.split_whitespace().collect();
        let Some(session) = tokens
            .iter()
            .filter_map(|token| token.strip_prefix("FERRYX_SESSION_ID="))
            .find(|id| ids.contains(id))
        else {
            continue;
        };
        let by_arg = tokens
            .windows(2)
            .any(|pair| pair[0] == "--session" && pair[1] == provider_id);
        let by_file = tokens
            .iter()
            .filter_map(|token| token.strip_prefix("PI_SESSION_FILE="))
            .any(|path| extract_session_id_from_path("omo", path).as_deref() == Some(provider_id));
        if !(by_arg || by_file) {
            continue;
        }
        match owner {
            Some(existing) if existing != session => return None,
            _ => owner = Some(session),
        }
    }
    owner.map(str::to_string)
}

#[cfg(windows)]
fn omo_conversation_owner_by_open_files(
    _provider_id: &str,
    _sessions: &[(String, u32)],
) -> Option<String> {
    None
}

#[cfg(not(windows))]
fn omo_conversation_owner_by_open_files(
    provider_id: &str,
    sessions: &[(String, u32)],
) -> Option<String> {
    let entries = process_table_entries()?;
    let owner_by_pid = session_by_descendant_pid(entries.entries(), sessions);
    if owner_by_pid.is_empty() {
        return None;
    }
    let pids = owner_by_pid
        .keys()
        .map(u32::to_string)
        .collect::<Vec<_>>()
        .join(",");
    let lsof = resolve_tool("lsof")?;
    // lsof exits non-zero when any listed pid is gone, so its stdout is read regardless.
    // `-n -P` keep lsof from resolving host names and port service names. Without them every
    // probe pays reverse DNS plus `/etc/services` lookups: measured 200 ms to 5 s of the spawn's
    // wall time for a local handle walk that needs neither.
    let output = ferryx_foundation::util::no_window_command(lsof)
        .args(["-n", "-P", "-a", "-p", &pids, "-Fpn"])
        .output()
        .ok()?;
    omo_conversation_owner_in_lsof(
        &String::from_utf8_lossy(&output.stdout),
        provider_id,
        &owner_by_pid,
    )
}

#[cfg(any(not(windows), test))]
fn session_by_descendant_pid<'a>(
    entries: &[(u32, u32, String)],
    sessions: &'a [(String, u32)],
) -> HashMap<u32, &'a str> {
    let mut children = HashMap::<u32, Vec<u32>>::new();
    for (pid, ppid, _) in entries {
        children.entry(*ppid).or_default().push(*pid);
    }
    let mut owner_by_pid = HashMap::new();
    for (session, root) in sessions {
        let mut queue = VecDeque::from([*root]);
        while let Some(pid) = queue.pop_front() {
            if owner_by_pid.insert(pid, session.as_str()).is_some() {
                continue;
            }
            if let Some(descendants) = children.get(&pid) {
                queue.extend(descendants.iter().copied());
            }
        }
    }
    owner_by_pid
}

#[cfg(any(not(windows), test))]
fn omo_conversation_owner_in_lsof(
    stdout: &str,
    provider_id: &str,
    owner_by_pid: &HashMap<u32, &str>,
) -> Option<String> {
    let mut current: Option<&str> = None;
    let mut owner: Option<&str> = None;
    for line in stdout.lines() {
        if let Some(pid) = line.strip_prefix('p') {
            current = pid
                .parse()
                .ok()
                .and_then(|pid| owner_by_pid.get(&pid).copied());
            continue;
        }
        let (Some(session), Some(path)) = (current, line.strip_prefix('n')) else {
            continue;
        };
        if extract_session_id_from_path("omo", path).as_deref() != Some(provider_id) {
            continue;
        }
        match owner {
            Some(existing) if existing != session => return None,
            _ => owner = Some(session),
        }
    }
    owner.map(str::to_string)
}

// One line per process: its arguments followed by its environment, as `ps -E` prints them.
#[cfg(all(not(target_os = "linux"), not(windows)))]
fn process_environment_table() -> Option<String> {
    let ps = resolve_tool("ps")?;
    let stdout = probe_stdout(
        "ps",
        ferryx_foundation::util::no_window_command(ps).args(["-axwwE", "-o", "command="]),
    )?;
    String::from_utf8(stdout).ok()
}

#[cfg(target_os = "linux")]
fn process_environment_table() -> Option<String> {
    let mut table = String::new();
    for entry in std::fs::read_dir("/proc").ok()?.flatten() {
        let path = entry.path();
        let (Ok(cmdline), Ok(environ)) = (
            std::fs::read(path.join("cmdline")),
            std::fs::read(path.join("environ")),
        ) else {
            continue;
        };
        table.push_str(&String::from_utf8_lossy(&cmdline).replace('\0', " "));
        table.push(' ');
        table.push_str(&String::from_utf8_lossy(&environ).replace('\0', " "));
        table.push('\n');
    }
    Some(table)
}

#[cfg(windows)]
fn process_environment_table() -> Option<String> {
    tracing::debug!("agent session discovery: environment discovery unavailable on Windows");
    None
}

// procps-ng ps rejects BSD's `-E`, so Linux reads the target process's
// NUL-separated /proc environment block instead of listing it through ps.
#[cfg(target_os = "linux")]
fn process_environment_output(pid: u32) -> Option<String> {
    let bytes = match std::fs::read(format!("/proc/{pid}/environ")) {
        Ok(bytes) => bytes,
        Err(error) => {
            tracing::debug!(pid, %error, "agent session discovery: /proc environ unreadable");
            return None;
        }
    };
    if bytes.is_empty() {
        return None;
    }
    // session_id_from_env_output tokenizes on whitespace, as it does for ps -E output.
    Some(String::from_utf8_lossy(&bytes).replace('\0', " "))
}

// Windows has neither /proc nor a BSD `ps -E`, so environment-based discovery is
// unavailable there and callers fall back to the process table and session
// directories; the None is logged rather than passed off as an empty environment.
#[cfg(windows)]
fn process_environment_output(pid: u32) -> Option<String> {
    tracing::debug!(
        pid,
        "agent session discovery: environment discovery unavailable on Windows"
    );
    None
}

#[cfg(all(not(target_os = "linux"), not(windows)))]
fn process_environment_output(pid: u32) -> Option<String> {
    let ps = resolve_tool("ps")?;
    let stdout = probe_stdout(
        "ps",
        ferryx_foundation::util::no_window_command(ps).args(["-Eww", "-p", &pid.to_string()]),
    )?;
    String::from_utf8(stdout).ok()
}

fn session_id_from_env_output(agent_type: &str, stdout: &str) -> Option<String> {
    stdout
        .split_whitespace()
        .filter_map(|part| part.strip_prefix("PI_SESSION_FILE="))
        .find_map(|path| extract_session_id_from_path(agent_type, path))
}

// lsof has no Windows counterpart, so the handle walk degrades to a logged None
// there instead of spawning a binary that cannot exist.
#[cfg(windows)]
fn lsof_session_id(pid: u32, _agent_type: &str) -> Option<String> {
    tracing::debug!(
        pid,
        "agent session discovery: lsof handle discovery unavailable on Windows"
    );
    None
}

/// Returns the session id only when every matched open path belongs to one conversation.
/// Multiple distinct session ids open on the same process are ambiguous and return `None`.
#[cfg(any(not(windows), test))]
fn unique_session_id_from_paths<S: AsRef<str>>(
    agent_type: &str,
    paths: impl IntoIterator<Item = S>,
) -> Option<String> {
    let mut found: Option<String> = None;
    let mut antigravity_dbs: HashMap<PathBuf, Option<rusqlite::Connection>> = HashMap::new();
    for path in paths {
        let raw_path = path.as_ref();
        let id = if agent_type == "antigravity" {
            let normalized = raw_path.replace('\\', "/");
            let Some((store_root, raw_id)) =
                antigravity_store_and_session_id_from_path(&normalized)
            else {
                continue;
            };
            // Subagents and workers run inside the parent `agy` process and often hold only child
            // conversation DBs open while the parent DB is closed; resolve each handle to its
            // top-level root conversation so discovery never binds a child session to the pane.
            let conn = antigravity_dbs
                .entry(store_root.clone())
                .or_insert_with(|| open_antigravity_summaries_db(&store_root));
            match conn.as_ref() {
                Some(conn) => match resolve_antigravity_root_in_db(conn, &raw_id) {
                    Some(root_id) => root_id,
                    None => continue,
                },
                None => raw_id,
            }
        } else {
            let Some(id) = extract_session_id_from_path(agent_type, raw_path) else {
                continue;
            };
            id
        };
        match &found {
            Some(existing) if existing != &id => return None,
            Some(_) => {}
            None => found = Some(id),
        }
    }
    found
}

#[cfg(not(windows))]
fn lsof_session_id(pid: u32, agent_type: &str) -> Option<String> {
    // Linux can name a process's open files without lsof, which minimal hosts (Arch, containers)
    // often lack: every /proc/<pid>/fd entry is a symlink to the open path.
    #[cfg(target_os = "linux")]
    if let Some(id) =
        proc_fd_session_id(std::path::Path::new(&format!("/proc/{pid}/fd")), agent_type)
    {
        return Some(id);
    }
    let lsof = resolve_tool("lsof")?;
    let stdout = probe_stdout(
        "lsof",
        // `-n -P` skip reverse DNS and service-name resolution for paths we only parse.
        ferryx_foundation::util::no_window_command(lsof).args([
            "-n",
            "-P",
            "-a",
            "-p",
            &pid.to_string(),
            "-Fn",
        ]),
    )?;
    let stdout = String::from_utf8(stdout).ok()?;
    unique_session_id_from_paths(
        agent_type,
        stdout.lines().filter_map(|line| line.strip_prefix('n')),
    )
}

/// The session named by any open file of a process, read from its `/proc/<pid>/fd` symlinks.
#[cfg(any(target_os = "linux", all(test, unix)))]
fn proc_fd_session_id(fd_dir: &std::path::Path, agent_type: &str) -> Option<String> {
    let targets = std::fs::read_dir(fd_dir)
        .ok()?
        .filter_map(|entry| std::fs::read_link(entry.ok()?.path()).ok())
        .map(|target| target.to_string_lossy().into_owned());
    unique_session_id_from_paths(agent_type, targets)
}

pub fn extract_session_id_from_path(agent_type: &str, path: &str) -> Option<String> {
    let agent_type = if agent_type == "cursor-agent" {
        "cursor"
    } else {
        agent_type
    };
    let normalized = path.replace('\\', "/");
    if agent_type.eq_ignore_ascii_case("gjc") {
        return gjc_session_id_from_path(&normalized);
    }
    match agent_type {
        "antigravity" => return antigravity_session_id_from_path(&normalized),
        "grok" => return grok_session_id_from_path(&normalized),
        "droid" => return droid_session_id_from_path(&normalized),
        "codex" => return codex_session_id_from_path(&normalized),
        "cline" => return cline_session_id_from_path(&normalized),
        // omp writes `<agentDir>/sessions/<cwd-slug>/<ts>_<UUIDv7>.jsonl`, agentDir defaulting to
        // `~/.omp/agent`; a named profile uses `~/.omp/profiles/<name>/agent`.
        "omp" => {
            let in_default = normalized.contains("/.omp/agent/sessions/");
            let in_profile =
                normalized.contains("/.omp/profiles/") && normalized.contains("/agent/sessions/");
            return if in_default || in_profile {
                uuid_from_session_path(&normalized)
            } else {
                None
            };
        }
        _ => {}
    }
    let markers = match agent_type {
        // The measured pi is senpi (facts/local.md:181): its store is
        // `<agentDir>/sessions/--<cwd slug>--/<ts>_<uuid>.jsonl` with agentDir
        // `$SENPI_CODING_AGENT_DIR`, else `~/.senpi/agent` (facts/local-1.md:341-344). Upstream pi
        // keeps `~/.pi/`.
        "pi" => {
            return pi_session_id_from_path(&normalized, |key| env::var_os(key));
        }
        // Every other store root is the agent's own registry entry, so a new agent needs no arm
        // here.
        other => registry::store_markers(other).unwrap_or_default(),
    };
    // A provider may own more than one store spelling (omo does, above), so this is a set of
    // accepted roots rather than one string.
    if !markers.iter().any(|marker| normalized.contains(*marker)) {
        return None;
    }
    uuid_from_session_path(&normalized)
}

const PI_STORE_MARKERS: [&str; 2] = ["/.pi/", "/.senpi/agent/sessions/"];

fn pi_session_id_from_path(
    normalized: &str,
    get_env: impl Fn(&str) -> Option<OsString>,
) -> Option<String> {
    let in_marker = PI_STORE_MARKERS
        .iter()
        .any(|marker| normalized.contains(*marker));
    let in_env_root = senpi_agent_dir(&get_env).is_some_and(|dir| {
        let root = format!(
            "{}/sessions/",
            dir.to_string_lossy()
                .replace('\\', "/")
                .trim_end_matches('/')
        );
        normalized.starts_with(&root)
    });
    if in_marker || in_env_root {
        uuid_from_session_path(normalized)
    } else {
        None
    }
}

/// `SENPI_CODING_AGENT_DIR`, the agent dir senpi uses instead of `~/.senpi/agent`.
fn senpi_agent_dir(get_env: &impl Fn(&str) -> Option<OsString>) -> Option<PathBuf> {
    get_env("SENPI_CODING_AGENT_DIR")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

/// Every pi session root: `$SENPI_CODING_AGENT_DIR/sessions` when set, senpi's default
/// `~/.senpi/agent/sessions`, and upstream pi's `~/.pi/agent/sessions`. The override is the
/// daemon's own value, which a pane may not share, so the default stays searched beside it.
fn pi_session_roots(get_env: impl Fn(&str) -> Option<OsString>) -> Vec<PathBuf> {
    let home = get_env("HOME")
        .filter(|value| !value.is_empty())
        .or_else(|| get_env("USERPROFILE").filter(|value| !value.is_empty()))
        .map(PathBuf::from);
    let mut roots: Vec<PathBuf> = Vec::new();
    let candidates = senpi_agent_dir(&get_env)
        .into_iter()
        .chain(
            home.iter()
                .flat_map(|home| [home.join(".senpi/agent"), home.join(".pi/agent")]),
        )
        .map(|dir| dir.join("sessions"));
    for root in candidates {
        if !roots.contains(&root) {
            roots.push(root);
        }
    }
    roots
}

fn uuid_from_session_path(path: &str) -> Option<String> {
    path.split(|ch: char| !ch.is_ascii_hexdigit() && ch != '-')
        .find(|part| {
            part.len() == 36
                && part.as_bytes().get(8) == Some(&b'-')
                && part.as_bytes().get(13) == Some(&b'-')
                && part.as_bytes().get(18) == Some(&b'-')
                && part.as_bytes().get(23) == Some(&b'-')
        })
        .map(str::to_string)
}

/// The path components below `marker`, or `None` when the path is outside that store.
fn components_after_marker<'a>(path: &'a str, marker: &str) -> Option<Vec<&'a str>> {
    let start = path.find(marker)? + marker.len();
    Some(
        path[start..]
            .split('/')
            .filter(|part| !part.is_empty())
            .collect(),
    )
}

// codex writes `~/.codex/sessions/<yyyy>/<mm>/<dd>/rollout-<yyyy>-<mm>-<dd>T<hh>-<mm>-<ss>-<id>.jsonl`
// (measured: cli/fixtures/agent_hook/codex-*.json). The timestamp is glued to the id with `-`, so
// the generic UUID scan reads one 45-character run and finds nothing; the id is the file stem's
// last 36 characters.
fn codex_session_id_from_path(path: &str) -> Option<String> {
    let parts = components_after_marker(path, "/.codex/sessions/")?;
    let stem = parts
        .last()?
        .strip_suffix(".jsonl")?
        .strip_prefix("rollout-")?;
    let id = stem.get(stem.len().checked_sub(36)?..)?;
    let separated = stem.len() == 36 || stem.as_bytes().get(stem.len() - 37) == Some(&b'-');
    (separated && is_valid_uuid(id)).then(|| id.to_string())
}

// grok keeps one directory per session: `~/.grok/sessions/<url-encoded cwd>/<id>/<file>`, where
// grok-minted ids are UUIDv7. The id is the directory directly under the cwd group, so a file
// beside the groups (the global `session_search.sqlite`) carries none.
fn grok_session_id_from_path(path: &str) -> Option<String> {
    let parts = components_after_marker(path, "/.grok/sessions/")?;
    match parts.as_slice() {
        [_group, id, _file, ..] if is_valid_uuid(id) => Some((*id).to_string()),
        _ => None,
    }
}

// droid writes `~/.factory/sessions/<cwd with / replaced by ->/<uuid>.jsonl` plus a sibling
// `<uuid>.settings.json`; the cwd slug may itself contain UUID-shaped text, so only the file
// name is read.
fn droid_session_id_from_path(path: &str) -> Option<String> {
    let parts = components_after_marker(path, "/.factory/sessions/")?;
    let [_slug, file] = parts.as_slice() else {
        return None;
    };
    let id = file
        .strip_suffix(".settings.json")
        .or_else(|| file.strip_suffix(".jsonl"))?;
    is_valid_uuid(id).then(|| id.to_string())
}

// cline keeps a directory per session, `~/.cline/data/sessions/<id>/<id>.json` and
// `<id>.messages.json`, with ids shaped `<epoch-ms>_<5 [a-z0-9]>`, not UUIDs.
fn cline_session_id_from_path(path: &str) -> Option<String> {
    let parts = components_after_marker(path, "/.cline/data/sessions/")?;
    let [id, file] = parts.as_slice() else {
        return None;
    };
    let stem = file
        .strip_suffix(".messages.json")
        .or_else(|| file.strip_suffix(".json"))?;
    (stem == *id && is_cline_session_id(id)).then(|| (*id).to_string())
}

fn is_cline_session_id(id: &str) -> bool {
    let Some((millis, suffix)) = id.split_once('_') else {
        return false;
    };
    !millis.is_empty()
        && millis.bytes().all(|b| b.is_ascii_digit())
        && suffix.len() == 5
        && suffix
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
}

fn is_valid_uuid(val: &str) -> bool {
    let trimmed = val.trim();
    if trimmed.len() != 36 {
        return false;
    }
    let bytes = trimmed.as_bytes();
    bytes[8] == b'-'
        && bytes[13] == b'-'
        && bytes[18] == b'-'
        && bytes[23] == b'-'
        && trimmed
            .chars()
            .all(|ch| ch.is_ascii_hexdigit() || ch == '-')
}

fn normalize_lookup_path(path: &str) -> String {
    let replaced = path.replace('\\', "/");
    let trimmed = replaced.trim_end_matches('/');
    if trimmed.is_empty() {
        "/".to_string()
    } else {
        trimmed.to_string()
    }
}

fn is_path_prefix(prefix: &str, target: &str) -> bool {
    let p = normalize_lookup_path(prefix);
    let t = normalize_lookup_path(target);
    if t == p {
        return true;
    }
    if let Some(rest) = t.strip_prefix(&p) {
        return rest.starts_with('/');
    }
    false
}

pub fn find_antigravity_conversation_id(json_str: &str, cwd: &str) -> Option<String> {
    let map: HashMap<String, String> = serde_json::from_str(json_str).ok()?;
    let target_norm = normalize_lookup_path(cwd);

    // 1. Exact match (comparing normalized path strings)
    for (key, id) in &map {
        if normalize_lookup_path(key) == target_norm && is_valid_uuid(id) {
            return Some(id.trim().to_string());
        }
    }

    // 2. Prefix fallback: find key that is a path prefix of cwd with greatest normalized length
    let mut best_match: Option<(&String, &String, usize)> = None;
    for (key, id) in &map {
        if is_path_prefix(key, cwd) && is_valid_uuid(id) {
            let key_len = normalize_lookup_path(key).len();
            match best_match {
                None => best_match = Some((key, id, key_len)),
                Some((_, _, best_len)) => {
                    if key_len > best_len {
                        best_match = Some((key, id, key_len));
                    }
                }
            }
        }
    }

    best_match.map(|(_, id, _)| id.trim().to_string())
}

/// The transcript antigravity keeps for conversation `id`, when `home` holds one.
pub fn antigravity_transcript(home: &std::path::Path, id: &str) -> Option<PathBuf> {
    if !is_valid_uuid(id) {
        return None;
    }
    let path = home
        .join(".gemini/antigravity-cli/brain")
        .join(id.trim())
        .join(".system_generated/logs/transcript_full.jsonl");
    path.is_file().then_some(path)
}

const ANTIGRAVITY_STORE_MARKER: &str = "/.gemini/antigravity-cli/";
#[cfg(any(not(windows), test))]
const ANTIGRAVITY_MAX_ANCESTOR_HOPS: usize = 16;

/// Extracts the `<home>/.gemini/antigravity-cli` store root from a path inside it.
pub(crate) fn antigravity_store_root_from_path(path: &str) -> Option<PathBuf> {
    let normalized = path.replace('\\', "/");
    let idx = normalized.find(ANTIGRAVITY_STORE_MARKER)?;
    Some(PathBuf::from(
        &normalized[..idx + ANTIGRAVITY_STORE_MARKER.len() - 1],
    ))
}

fn antigravity_store_and_session_id_from_path(normalized: &str) -> Option<(PathBuf, String)> {
    let store_root = antigravity_store_root_from_path(normalized)?;
    if let Some(parts) =
        components_after_marker(normalized, "/.gemini/antigravity-cli/conversations/")
    {
        if let [file] = parts.as_slice() {
            let id = file
                .strip_suffix(".db-wal")
                .or_else(|| file.strip_suffix(".db-shm"))
                .or_else(|| file.strip_suffix(".db"))?;
            return is_valid_uuid(id).then(|| (store_root, id.to_string()));
        }
        return None;
    }
    let parts = components_after_marker(normalized, "/.gemini/antigravity-cli/brain/")?;
    match parts.as_slice() {
        [id, ".system_generated", "logs", "transcript_full.jsonl"] if is_valid_uuid(id) => {
            Some((store_root, (*id).to_string()))
        }
        _ => None,
    }
}

fn open_antigravity_summaries_db(store_root: &Path) -> Option<rusqlite::Connection> {
    let db_path = store_root.join("conversation_summaries.db");
    if !db_path.is_file() {
        return None;
    }
    let conn = rusqlite::Connection::open_with_flags(
        &db_path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .ok()?;
    let _ = conn.busy_timeout(Duration::from_millis(50));
    Some(conn)
}

enum AntigravitySummaryRow {
    Missing,
    Found {
        parent_id: Option<String>,
        spawner_id: Option<String>,
        non_top_level: bool,
    },
}

fn query_antigravity_summary_row(conn: &rusqlite::Connection, id: &str) -> AntigravitySummaryRow {
    let full = conn.query_row(
        "SELECT parent_conversation_id, spawner_conversation_id, CAST(non_top_level AS INTEGER) \
         FROM conversation_summaries WHERE conversation_id = ?1",
        [id],
        |row| {
            let parent: Option<String> = row.get(0)?;
            let spawner: Option<String> = row.get(1)?;
            let non_top: i64 = row.get::<_, Option<i64>>(2)?.unwrap_or(0);
            Ok((parent, spawner, non_top != 0))
        },
    );
    match full {
        Ok((parent, spawner, non_top_level)) => AntigravitySummaryRow::Found {
            parent_id: parent
                .filter(|s| is_valid_uuid(s))
                .map(|s| s.trim().to_string()),
            spawner_id: spawner
                .filter(|s| is_valid_uuid(s))
                .map(|s| s.trim().to_string()),
            non_top_level,
        },
        Err(rusqlite::Error::QueryReturnedNoRows) => AntigravitySummaryRow::Missing,
        Err(_) => {
            // Older `conversation_summaries.db` schemas only carry `parent_conversation_id`.
            match conn.query_row(
                "SELECT parent_conversation_id FROM conversation_summaries WHERE conversation_id = ?1",
                [id],
                |row| row.get::<_, Option<String>>(0),
            ) {
                Ok(parent) => AntigravitySummaryRow::Found {
                    parent_id: parent
                        .filter(|s| is_valid_uuid(s))
                        .map(|s| s.trim().to_string()),
                    spawner_id: None,
                    non_top_level: false,
                },
                Err(_) => AntigravitySummaryRow::Missing,
            }
        }
    }
}

/// Walks `parent_conversation_id` / `spawner_conversation_id` links up to the top-level root
/// conversation. Returns `None` for orphan `non_top_level` conversations or cycles.
#[cfg(any(not(windows), test))]
fn resolve_antigravity_root_in_db(conn: &rusqlite::Connection, id: &str) -> Option<String> {
    let mut current = id.trim().to_string();
    let mut visited = HashSet::new();
    for _ in 0..ANTIGRAVITY_MAX_ANCESTOR_HOPS {
        if !visited.insert(current.clone()) {
            return None;
        }
        match query_antigravity_summary_row(conn, &current) {
            AntigravitySummaryRow::Missing => return Some(current),
            AntigravitySummaryRow::Found {
                parent_id,
                spawner_id,
                non_top_level,
            } => {
                let ancestor = parent_id
                    .filter(|p| p != &current)
                    .or_else(|| spawner_id.filter(|s| s != &current));
                if let Some(next) = ancestor {
                    current = next;
                    continue;
                }
                if non_top_level {
                    return None;
                }
                return Some(current);
            }
        }
    }
    None
}

/// Whether `conversation_id` is recorded as a child (subagent / workflow / swarm worker) in
/// `<store_root>/conversation_summaries.db`. Returns `false` when the index is absent or does not
/// classify the conversation as non-top-level.
pub(crate) fn antigravity_is_child_conversation_in_store(
    store_root: &Path,
    conversation_id: &str,
) -> bool {
    let id = conversation_id.trim();
    if !is_valid_uuid(id) {
        return false;
    }
    let Some(conn) = open_antigravity_summaries_db(store_root) else {
        return false;
    };
    match query_antigravity_summary_row(&conn, id) {
        AntigravitySummaryRow::Missing => false,
        AntigravitySummaryRow::Found {
            parent_id,
            spawner_id,
            non_top_level,
        } => {
            non_top_level
                || parent_id.as_deref().is_some_and(|parent| parent != id)
                || spawner_id.as_deref().is_some_and(|spawner| spawner != id)
        }
    }
}

// antigravity keeps per-conversation SQLite databases at
// `~/.gemini/antigravity-cli/conversations/<uuid>.db` (plus `-wal`/`-shm` while active) and
// hook-reported transcripts at
// `~/.gemini/antigravity-cli/brain/<uuid>/.system_generated/logs/transcript_full.jsonl`.
// Matching the exact transcript filename prevents `lsof` (which holds directory handles on many
// historical `brain/<uuid>` folders) from ever mistaking an unrelated directory for the live id.
fn antigravity_session_id_from_path(path: &str) -> Option<String> {
    antigravity_store_and_session_id_from_path(path).map(|(_, id)| id)
}

fn antigravity_last_conversation_id(agent_pid: Option<u32>, root_pid: u32) -> Option<String> {
    let target_cwd = agent_pid
        .and_then(ferryx_foundation::util::process_cwd)
        .or_else(|| ferryx_foundation::util::process_cwd(root_pid))?;

    let normalized_cwd = ferryx_foundation::util::normalize_process_cwd(&target_cwd);
    let cwd_str = normalized_cwd.to_string_lossy();
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)?;
    let cache_path = home.join(".gemini/antigravity-cli/cache/last_conversations.json");
    let contents = std::fs::read_to_string(&cache_path).ok()?;
    find_antigravity_conversation_id(&contents, &cwd_str)
}

fn opencode_session_id(agent_pid: Option<u32>, root_pid: u32) -> Option<String> {
    let cwd = agent_pid
        .and_then(ferryx_foundation::util::process_cwd)
        .or_else(|| ferryx_foundation::util::process_cwd(root_pid))?;
    let cwd_str = cwd.to_string_lossy();

    if let Some(home) = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
    {
        let db_path = home.join(".local/share/opencode/opencode.db");
        if db_path.exists() {
            if let Some(id) = opencode_session_id_from_sqlite(&db_path, &cwd_str) {
                return Some(id);
            }
        }
    }

    opencode_session_id_from_cli(&cwd_str)
}

fn is_valid_opencode_session_id(id: &str) -> bool {
    let trimmed = id.trim();
    if !trimmed.starts_with("ses_") || trimmed.len() < 10 || trimmed.len() > 128 {
        return false;
    }
    trimmed["ses_".len()..]
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '-')
}

fn opencode_session_id_from_sqlite(db_path: &Path, cwd: &str) -> Option<String> {
    let conn = rusqlite::Connection::open_with_flags(
        db_path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .ok()?;
    let _ = conn.busy_timeout(Duration::from_millis(200));
    let id: String = conn
        .query_row(
            "SELECT id FROM session WHERE directory = ?1 ORDER BY time_updated DESC LIMIT 1;",
            [cwd],
            |row| row.get(0),
        )
        .ok()?;
    let id = id.trim();
    if is_valid_opencode_session_id(id) {
        Some(id.to_string())
    } else {
        None
    }
}

fn opencode_session_id_from_cli(cwd: &str) -> Option<String> {
    let opencode = resolve_tool("opencode")?;
    let stdout = probe_stdout(
        "opencode",
        ferryx_foundation::util::no_window_command(opencode)
            .args(["session", "list", "--format", "json", "-n", "10"]),
    )?;

    parse_opencode_session_list_json(&String::from_utf8(stdout).ok()?, cwd)
}

pub fn parse_opencode_session_list_json(json_str: &str, cwd: &str) -> Option<String> {
    #[derive(serde::Deserialize)]
    struct OpencodeSessionItem {
        id: Option<String>,
        directory: Option<String>,
    }

    let items: Vec<OpencodeSessionItem> = serde_json::from_str(json_str).ok()?;
    for item in items {
        if let (Some(id), Some(dir)) = (item.id, item.directory) {
            if (is_path_prefix(&dir, cwd) || is_path_prefix(cwd, &dir))
                && is_valid_opencode_session_id(&id)
            {
                return Some(id);
            }
        }
    }
    None
}

/// The folder maho (and pi) keep `cwd`'s conversations in under the agent folder `agent_dir`,
/// `<agent_dir>/sessions/--<cwd with separators as dashes>--`.
pub fn pi_session_dir(agent_dir: &Path, cwd: &str) -> PathBuf {
    agent_dir.join("sessions").join(encode_pi_safe_path(cwd))
}

fn encode_pi_safe_path(cwd: &str) -> String {
    let trimmed = cwd.trim_matches(|c| c == '/' || c == '\\');
    let clean = trimmed.replace(['/', '\\', ':'], "-");
    format!("--{}--", clean)
}

fn pi_session_id_from_cwd(agent_pid: Option<u32>, root_pid: u32) -> Option<String> {
    let cwd = agent_pid
        .and_then(ferryx_foundation::util::process_cwd)
        .or_else(|| ferryx_foundation::util::process_cwd(root_pid))?;
    let cwd_str = cwd.to_string_lossy();
    pi_session_id_from_session_dirs(&pi_session_roots(|key| env::var_os(key)), &cwd_str)
}

/// Locates the on-disk transcript JSONL for a `pi` session id across all configured pi roots.
/// `pi --session` requires the transcript file path, so local process discovery attaches it here.
pub fn pi_transcript_path_for_id(id: &str) -> Option<String> {
    pi_transcript_path_for_id_in(&pi_session_roots(|key| env::var_os(key)), id)
}

fn pi_transcript_path_for_id_in(roots: &[PathBuf], id: &str) -> Option<String> {
    if !is_valid_uuid(id) {
        return None;
    }
    for root in roots {
        let Ok(dirs) = std::fs::read_dir(root) else {
            continue;
        };
        for dir in dirs.flatten() {
            if !dir.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                continue;
            }
            let Ok(files) = std::fs::read_dir(dir.path()) else {
                continue;
            };
            for file in files.flatten() {
                let path = file.path();
                if path.extension().and_then(|ext| ext.to_str()) != Some("jsonl") {
                    continue;
                }
                let path_str = path.to_string_lossy();
                if uuid_from_session_path(&path_str).as_deref() == Some(id) {
                    return Some(path_str.into_owned());
                }
            }
        }
    }
    None
}

/// The newest transcript for `cwd` across every pi session root.
fn pi_session_id_from_session_dirs(roots: &[PathBuf], cwd: &str) -> Option<String> {
    let safe_dir = encode_pi_safe_path(cwd);
    let mut entries: Vec<_> = roots
        .iter()
        .filter_map(|root| std::fs::read_dir(root.join(&safe_dir)).ok())
        .flatten()
        .filter_map(|e| e.ok())
        .filter(|e| {
            e.path()
                .extension()
                .map(|ext| ext == "jsonl")
                .unwrap_or(false)
        })
        .collect();

    entries.sort_by_key(|e| {
        e.metadata()
            .and_then(|m| m.modified())
            .unwrap_or(std::time::SystemTime::UNIX_EPOCH)
    });

    for entry in entries.iter().rev() {
        let path = entry.path();
        let path_str = path.to_string_lossy();
        if let Some(uuid) = uuid_from_session_path(&path_str) {
            return Some(uuid);
        }
    }
    None
}

// GJC (gajae-code) stores managed sessions at
// ~/.gjc/agent/sessions/<v2-scope>/<timestamp>_<sessionId>.jsonl; XDG data homes
// flatten the `agent/` segment (optionally under profiles/<profile>/). gjc mints
// session IDs as UUIDv7 (`Bun.randomUUIDv7()`); the ID is read from the file name,
// whose `<timestamp>_` prefix the parser strips.
fn gjc_session_id_from_path(path: &str) -> Option<String> {
    let in_agent_layout = path.contains("/.gjc/agent/sessions/");
    let in_xdg_layout = match path.find("/gjc/") {
        Some(start) => path[start..].contains("/sessions/"),
        None => false,
    };
    if !in_agent_layout && !in_xdg_layout {
        return None;
    }
    let file_name = path.rsplit('/').next()?;
    let id = file_name.strip_suffix(".jsonl")?.rsplit('_').next()?;
    let len = id.len();
    if (8..=64).contains(&len) && id.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-') {
        return Some(id.to_string());
    }
    None
}

pub fn detect_agents(names: &[String]) -> Vec<AgentDetection> {
    let search_paths = search_paths();
    names
        .iter()
        .map(|name| name.trim())
        .filter(|name| !name.is_empty())
        .map(|name| {
            let path = resolve_binary(name, search_paths);
            AgentDetection {
                name: name.to_string(),
                available: path.is_some(),
                path: path.map(|p| p.to_string_lossy().into_owned()),
            }
        })
        .collect()
}

// Discovery probes system tools by bare name so PATH decides the location on
// every platform (PATHEXT covers npm .cmd shims on Windows); a missing tool
// yields None instead of a failed spawn.
fn resolve_tool(name: &str) -> Option<PathBuf> {
    let resolved = resolve_binary(name, search_paths());
    if resolved.is_none() {
        tracing::debug!(
            tool = name,
            "agent session discovery: tool missing from PATH"
        );
    }
    resolved
}

// Probe failures used to return None silently, which hid every platform
// difference; log them and keep the None-on-failure contract.
fn probe_stdout(tool: &str, command: &mut std::process::Command) -> Option<Vec<u8>> {
    let output = match command.output() {
        Ok(output) => output,
        Err(error) => {
            tracing::debug!(tool, %error, "agent session discovery: probe failed to spawn");
            return None;
        }
    };
    if !output.status.success() {
        tracing::debug!(
            tool,
            code = ?output.status.code(),
            "agent session discovery: probe exited non-zero"
        );
        return None;
    }
    Some(output.stdout)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_miss_is_sure_only_when_the_login_path_is_known() {
        assert_eq!(presence(true, false), AgentPresence::Found);
        assert_eq!(presence(true, true), AgentPresence::Found);
        assert_eq!(presence(false, false), AgentPresence::Missing);
        assert_eq!(presence(false, true), AgentPresence::Unknown);
    }

    #[test]
    fn agent_presence_agrees_with_detect_agents() {
        for name in [
            if cfg!(windows) { "cmd" } else { "sh" },
            "definitely-not-a-real-binary-xyz",
        ] {
            let listed = detect_agents(&[name.to_owned()])[0].available;
            let presence = agent_presence(name);
            assert_eq!(presence == AgentPresence::Found, listed, "{name}");
            assert_ne!(
                presence == AgentPresence::Missing,
                listed || login_path_unknown(),
                "{name}"
            );
        }
    }

    /// An absolute override base on every target (`/o` is not absolute on Windows).
    fn abs(rel: &str) -> PathBuf {
        let base = if cfg!(windows) {
            PathBuf::from(r"C:\o")
        } else {
            PathBuf::from("/o")
        };
        rel.split('/').fold(base, |path, part| path.join(part))
    }

    /// Roots for a fake environment; never reads or writes this process's environment.
    fn roots_with(vars: &[(&str, PathBuf)], windows: bool) -> HashMap<CanonicalProvider, PathBuf> {
        let env: HashMap<String, OsString> = vars
            .iter()
            .map(|(key, value)| (key.to_string(), value.clone().into_os_string()))
            .collect();
        provider_history_roots_for(Path::new("/home/dev"), |key| env.get(key).cloned(), windows)
            .into_iter()
            .collect()
    }

    fn root_for(vars: &[(&str, PathBuf)], provider: CanonicalProvider) -> PathBuf {
        roots_with(vars, false)
            .remove(&provider)
            .expect("every provider has a root")
    }

    #[test]
    fn provider_history_roots_maps_every_provider_to_its_measured_home_dir() {
        let home = Path::new("/home/dev");
        let roots = provider_history_roots_with_env(home, |_| None);
        assert_eq!(
            roots,
            vec![
                (
                    CanonicalProvider::Claude,
                    PathBuf::from("/home/dev/.claude/projects")
                ),
                (
                    CanonicalProvider::Codex,
                    PathBuf::from("/home/dev/.codex/sessions")
                ),
                (
                    CanonicalProvider::Omo,
                    PathBuf::from("/home/dev/.omo/agent/sessions")
                ),
                (
                    CanonicalProvider::Pi,
                    PathBuf::from("/home/dev/.senpi/agent/sessions")
                ),
                (
                    CanonicalProvider::Omp,
                    PathBuf::from("/home/dev/.omp/agent/sessions")
                ),
                (
                    CanonicalProvider::Gjc,
                    PathBuf::from("/home/dev/.gjc/agent/sessions")
                ),
                (
                    CanonicalProvider::Antigravity,
                    PathBuf::from("/home/dev/.gemini/antigravity-cli")
                ),
                (
                    CanonicalProvider::Opencode,
                    PathBuf::from("/home/dev/.local/share/opencode")
                ),
                (
                    CanonicalProvider::Copilot,
                    PathBuf::from("/home/dev/.copilot/session-state")
                ),
                (
                    CanonicalProvider::Cursor,
                    PathBuf::from("/home/dev/.cursor/chats")
                ),
                (
                    CanonicalProvider::Kimi,
                    PathBuf::from("/home/dev/.kimi/sessions")
                ),
                (
                    CanonicalProvider::Cline,
                    PathBuf::from("/home/dev/.cline/data/sessions")
                ),
                (
                    CanonicalProvider::Grok,
                    PathBuf::from("/home/dev/.grok/sessions")
                ),
                (
                    CanonicalProvider::Droid,
                    PathBuf::from("/home/dev/.factory/sessions")
                ),
                (
                    CanonicalProvider::Crush,
                    PathBuf::from("/home/dev/.local/share/crush")
                ),
            ]
        );
    }

    #[test]
    fn every_canonical_provider_has_exactly_one_history_root() {
        let roots = provider_history_roots_with_env(Path::new("/home/dev"), |_| None);
        for provider in crate::history::PROVIDERS {
            assert_eq!(
                roots
                    .iter()
                    .filter(|(candidate, _)| *candidate == provider)
                    .count(),
                1,
                "{provider:?} must have exactly one configured history root",
            );
        }
    }

    #[test]
    fn history_root_honours_claude_config_dir() {
        let dir = abs("claude");
        assert_eq!(
            root_for(
                &[("CLAUDE_CONFIG_DIR", dir.clone())],
                CanonicalProvider::Claude
            ),
            dir.join("projects")
        );
    }

    #[test]
    fn history_root_honours_codex_home() {
        let dir = abs("codex");
        assert_eq!(
            root_for(&[("CODEX_HOME", dir.clone())], CanonicalProvider::Codex),
            dir.join("sessions")
        );
    }

    #[test]
    fn history_root_honours_omo_coding_agent_dir() {
        let dir = abs("omo-agent");
        assert_eq!(
            root_for(
                &[("OMO_CODING_AGENT_DIR", dir.clone())],
                CanonicalProvider::Omo
            ),
            dir.join("sessions")
        );
    }

    #[test]
    fn history_root_honours_senpi_coding_agent_dir_for_pi() {
        let dir = abs("senpi-agent");
        assert_eq!(
            root_for(
                &[("SENPI_CODING_AGENT_DIR", dir.clone())],
                CanonicalProvider::Pi
            ),
            dir.join("sessions")
        );
    }

    #[test]
    fn history_root_prefers_senpi_session_dir_over_agent_dir_for_pi() {
        let sessions = abs("pi-sessions");
        let vars = [
            ("SENPI_CODING_AGENT_DIR", abs("senpi-agent")),
            ("SENPI_CODING_AGENT_SESSION_DIR", sessions.clone()),
        ];
        assert_eq!(root_for(&vars, CanonicalProvider::Pi), sessions);
    }

    #[test]
    fn history_root_honours_pi_coding_agent_dir_for_omp() {
        let dir = abs("omp-agent");
        assert_eq!(
            root_for(
                &[("PI_CODING_AGENT_DIR", dir.clone())],
                CanonicalProvider::Omp
            ),
            dir.join("sessions")
        );
    }

    #[test]
    fn history_root_honours_gjc_coding_agent_dir() {
        let dir = abs("gjc-agent");
        assert_eq!(
            root_for(
                &[("GJC_CODING_AGENT_DIR", dir.clone())],
                CanonicalProvider::Gjc
            ),
            dir.join("sessions")
        );
    }

    #[test]
    fn history_root_honours_grok_home() {
        let dir = abs("grok");
        assert_eq!(
            root_for(&[("GROK_HOME", dir.clone())], CanonicalProvider::Grok),
            dir.join("sessions")
        );
    }

    #[test]
    fn history_root_honours_factory_home_override_as_a_home() {
        let dir = abs("factory-home");
        assert_eq!(
            root_for(
                &[("FACTORY_HOME_OVERRIDE", dir.clone())],
                CanonicalProvider::Droid
            ),
            dir.join(".factory").join("sessions"),
        );
    }

    #[test]
    fn history_root_honours_xdg_data_home_for_opencode_and_crush() {
        let dir = abs("xdg-data");
        let roots = roots_with(&[("XDG_DATA_HOME", dir.clone())], false);
        assert_eq!(roots[&CanonicalProvider::Opencode], dir.join("opencode"));
        assert_eq!(roots[&CanonicalProvider::Crush], dir.join("crush"));
    }

    #[test]
    fn history_root_prefers_crush_global_data_over_xdg_data_home() {
        let global = abs("crush-global");
        let vars = [
            ("XDG_DATA_HOME", abs("xdg-data")),
            ("CRUSH_GLOBAL_DATA", global.clone()),
        ];
        assert_eq!(root_for(&vars, CanonicalProvider::Crush), global);
    }

    #[test]
    fn history_root_uses_localappdata_for_crush_on_windows_only() {
        let local = abs("localappdata");
        let vars = [("LOCALAPPDATA", local.clone())];
        assert_eq!(
            roots_with(&vars, true)[&CanonicalProvider::Crush],
            local.join("crush")
        );
        assert_eq!(
            roots_with(&vars, false)[&CanonicalProvider::Crush],
            PathBuf::from("/home/dev/.local/share/crush"),
        );
        // XDG_DATA_HOME still wins over LOCALAPPDATA (facts/remote-crush.md:110 order).
        let xdg = abs("xdg-data");
        let both = [("LOCALAPPDATA", local), ("XDG_DATA_HOME", xdg.clone())];
        assert_eq!(
            roots_with(&both, true)[&CanonicalProvider::Crush],
            xdg.join("crush")
        );
    }

    #[test]
    fn history_root_ignores_empty_and_relative_overrides() {
        let vars = [
            ("GROK_HOME", PathBuf::from("relative/grok")),
            ("CODEX_HOME", PathBuf::new()),
        ];
        let roots = roots_with(&vars, false);
        assert_eq!(
            roots[&CanonicalProvider::Grok],
            PathBuf::from("/home/dev/.grok/sessions")
        );
        assert_eq!(
            roots[&CanonicalProvider::Codex],
            PathBuf::from("/home/dev/.codex/sessions")
        );
    }

    #[test]
    fn omo_session_id_in_table_uses_the_owning_process_only() {
        let table = concat!(
            "bun /x/senpi/dist/bundle/cli.js --session 01a0-mine FERRYX_SESSION_ID=pty-a HOME=/h\n",
            "bun /x/senpi/dist/bundle/cli.js --session 01a0-other FERRYX_SESSION_ID=pty-b\n",
            "bun /x/senpi/dist/bundle/cli.js FERRYX_SESSION_ID=pty-c PI_SESSION_FILE=/h/.omo/sessions/--p--/2026_01a0d650-db7a-7817-a21b-7be552a81e89.jsonl\n",
            "/bin/zsh -l FERRYX_SESSION_ID=pty-a\n",
        );
        assert_eq!(
            omo_session_id_in_table(table, "pty-a").as_deref(),
            Some("01a0-mine")
        );
        assert_eq!(
            omo_session_id_in_table(table, "pty-b").as_deref(),
            Some("01a0-other")
        );
        assert_eq!(
            omo_session_id_in_table(table, "pty-c").as_deref(),
            Some("01a0d650-db7a-7817-a21b-7be552a81e89")
        );
        assert_eq!(
            omo_session_id_in_table(table, "pty-"),
            None,
            "prefix must not match"
        );
        assert_eq!(omo_session_id_in_table(table, "pty-z"), None);
    }

    #[test]
    fn omo_session_id_in_table_refuses_two_conversations_in_one_session() {
        let table = concat!(
            "bun cli.js --session 01a0-one FERRYX_SESSION_ID=pty-a\n",
            "bun cli.js --session 01a0-two FERRYX_SESSION_ID=pty-a\n",
            "bun cli.js --session 01a0-one FERRYX_SESSION_ID=pty-b\n",
            "bun cli.js --session 01a0-one FERRYX_SESSION_ID=pty-b\n",
        );
        assert_eq!(omo_session_id_in_table(table, "pty-a"), None);
        assert_eq!(
            omo_session_id_in_table(table, "pty-b").as_deref(),
            Some("01a0-one")
        );
    }

    #[test]
    fn omo_conversation_owner_in_table_finds_the_live_session_running_it() {
        let conversation = "01a17077-db89-7bd2-b57b-da531f61b34d";
        let table = format!(
            "mhc --session {conversation} FERRYX_SESSION_ID=pty-a HOME=/h\n\
             bun cli.js FERRYX_SESSION_ID=pty-b PI_SESSION_FILE=/h/.omo/agent/sessions/--p--/2026_01a170ef-9631-78d3-bc77-5e0233e39233.jsonl\n\
             mhc --session {conversation} FERRYX_SESSION_ID=pty-gone\n"
        );
        let ids = HashSet::from(["pty-a", "pty-b"]);
        assert_eq!(
            omo_conversation_owner_in_table(&table, conversation, &ids).as_deref(),
            Some("pty-a")
        );
        assert_eq!(
            omo_conversation_owner_in_table(&table, "01a170ef-9631-78d3-bc77-5e0233e39233", &ids)
                .as_deref(),
            Some("pty-b")
        );
        assert_eq!(
            omo_conversation_owner_in_table(&table, "01a0b028-8789-7683-9220-66d6ca855b24", &ids),
            None
        );
        let both = HashSet::from(["pty-a", "pty-gone"]);
        assert_eq!(
            omo_conversation_owner_in_table(&table, conversation, &both),
            None
        );
    }

    #[test]
    fn omo_conversation_owner_in_lsof_maps_an_open_transcript_to_its_session() {
        let entries = vec![
            (100, 1, "/bin/zsh -l".to_string()),
            (101, 100, "mhc".to_string()),
            (200, 1, "/bin/zsh -l".to_string()),
        ];
        let sessions = vec![("pty-a".to_string(), 100), ("pty-b".to_string(), 200)];
        let owners = session_by_descendant_pid(&entries, &sessions);
        assert_eq!(owners.get(&101), Some(&"pty-a"));
        let stdout = concat!(
            "p101\n",
            "n/h/.omo/sessions/--p--/2026-10-25T02-31-52-201Z_01a170e6-6e89-7900-a2a9-112ec1393d5e.jsonl.lock\n",
            "n/h/.omo/memory/sidecars/2026_01a1713f-5231-7c62-8826-108555b19c46.jsonl.lock\n",
            "p200\n",
            "n/dev/ttys001\n",
        );
        assert_eq!(
            omo_conversation_owner_in_lsof(stdout, "01a170e6-6e89-7900-a2a9-112ec1393d5e", &owners)
                .as_deref(),
            Some("pty-a")
        );
        assert_eq!(
            omo_conversation_owner_in_lsof(stdout, "01a1713f-5231-7c62-8826-108555b19c46", &owners),
            None,
            "a file outside the omo transcript store is not the conversation"
        );
    }

    #[test]
    fn test_agents_detect_existing_and_nonexistent_binaries() {
        let (existing_a, existing_b) = if cfg!(windows) {
            ("cmd", "powershell")
        } else {
            ("sh", "ls")
        };
        let results = detect_agents(&[
            existing_a.into(),
            existing_b.into(),
            "definitely-not-a-real-binary-xyz".into(),
            "".into(),
            "   ".into(),
        ]);

        assert_eq!(results.len(), 3);
        assert_eq!(results[0].name, existing_a);
        assert!(results[0].available);
        assert!(results[0].path.is_some());
        assert_eq!(results[1].name, existing_b);
        assert!(results[1].available);
        assert_eq!(results[2].name, "definitely-not-a-real-binary-xyz");
        assert!(!results[2].available);
        assert!(results[2].path.is_none());
    }

    #[test]
    fn test_agents_detect_rejects_path_shaped_names() {
        let results = detect_agents(&["/bin/sh".into(), "../sh".into()]);
        assert_eq!(results.len(), 2);
        assert!(results.iter().all(|r| !r.available));
    }

    #[test]
    fn test_agents_detect_does_not_spawn_which() {
        let src = include_str!("agent_discovery.rs");
        assert!(
            !src.contains("Command::new(\"which\")"),
            "agent detection must scan PATH in-process"
        );
    }

    #[test]
    fn test_agent_detection_serde_camel_case() {
        let detection = AgentDetection {
            name: "claude".into(),
            available: true,
            path: None,
        };
        let json = serde_json::to_string(&detection).expect("serialize");
        assert_eq!(json, r#"{"name":"claude","available":true}"#);

        let decoded: AgentDetection = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(decoded, detection);
    }

    #[test]
    fn session_discovery_extracts_supported_paths_only() {
        assert_eq!(
            extract_session_id_from_path(
                "claude",
                "/Users/me/.claude/projects/repo/11111111-2222-3333-4444-555555555555.jsonl",
            ),
            Some("11111111-2222-3333-4444-555555555555".to_string())
        );
        assert_eq!(extract_session_id_from_path("opencode", "/tmp/id"), None);
    }

    #[cfg(unix)]
    #[test]
    fn a_resumed_mhc_that_holds_no_transcript_is_found_by_its_argv() {
        use std::io::BufRead;
        let id = "01a27518-5364-7ee1-a45e-5b828597d008";
        let root = tempfile::tempdir().unwrap();
        let mhc = root.path().join("mhc");
        std::os::unix::fs::symlink("/bin/sh", &mhc).unwrap();
        // The pane's shell, with an mhc below it that waits on stdin.
        let mut pane = std::process::Command::new("/bin/sh")
            .args([
                "-c",
                r#""$0" -c "echo ready; read line" --session "$1"; true"#,
            ])
            .arg(&mhc)
            .arg(id)
            .env_remove("PI_SESSION_FILE")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let mut ready = String::new();
        std::io::BufReader::new(pane.stdout.take().unwrap())
            .read_line(&mut ready)
            .unwrap();
        let found = discover_agent_session(pane.id(), "maho");
        drop(pane.stdin.take());
        pane.wait().unwrap();
        assert_eq!(ready, "ready\n");
        assert_eq!(found, Some((id.to_string(), DiscoverySource::LaunchArgv)));
    }

    // The path is the one a running mhc holds open: the transcript's lock file, not the transcript.
    #[test]
    fn session_discovery_finds_a_maho_conversation_kept_in_the_omo_store() {
        let id = "01a27518-5364-7ee1-a45e-5b828597d008";
        for root in [".omo/sessions", ".omo/agent/sessions"] {
            assert_eq!(
                extract_session_id_from_path(
                    "maho",
                    &format!("/Users/me/{root}/--repo--/2026-12-14T15-07-38-212Z_{id}.jsonl.lock"),
                ),
                Some(id.to_string()),
                "{root}"
            );
        }
    }

    #[test]
    fn session_discovery_accepts_both_omo_store_spellings() {
        let id = "01a112e9-02b1-7857-b11d-967060362583";
        // The current layout: the agent dir carries a `sessions` segment.
        assert_eq!(
            extract_session_id_from_path(
                "omo",
                &format!(
                    "/Users/me/.omo/agent/sessions/--repo--/2026-10-07T09-00-00.000Z_{id}.jsonl"
                ),
            ),
            Some(id.to_string())
        );
        // The legacy flat layout, which the same reader and the resume-cwd search both scan.
        assert_eq!(
            extract_session_id_from_path(
                "omo",
                &format!("/Users/me/.omo/sessions/--repo--/2026-10-07T09-00-00.000Z_{id}.jsonl"),
            ),
            Some(id.to_string())
        );
        // A Windows spelling normalizes its separators before the marker test.
        assert_eq!(
            extract_session_id_from_path(
                "omo",
                &format!(
                    r"C:\Users\me\.omo\agent\sessions\--repo--\2026-10-07T09-00-00.000Z_{id}.jsonl"
                ),
            ),
            Some(id.to_string())
        );
        // The reader's own store root is still required: an unrelated .omo path is not a transcript.
        assert_eq!(
            extract_session_id_from_path("omo", &format!("/Users/me/.omo/cache/{id}.jsonl"),),
            None
        );
        // And a file the omo store holds but whose name carries no UUID is not one either.
        assert_eq!(
            extract_session_id_from_path(
                "omo",
                "/Users/me/.omo/agent/sessions/--repo--/2026-10-07T09-00-00.000Z_not-a-uuid.jsonl",
            ),
            None
        );
    }

    #[test]
    fn session_discovery_extracts_gjc_short_hex_ids() {
        assert_eq!(
            extract_session_id_from_path(
                "gjc",
                "/Users/me/.gjc/agent/sessions/v2-scopeid/2026-02-16T10-20-30.000Z_1f9d2a6b9c0d1234.jsonl",
            ),
            Some("1f9d2a6b9c0d1234".to_string())
        );
        assert_eq!(
            extract_session_id_from_path(
                "gjc",
                "/Users/me/.local/share/gjc/profiles/work/sessions/v2-scopeid/2026-02-16T10-20-30.000Z_1f9d2a6b9c0d1234.jsonl",
            ),
            Some("1f9d2a6b9c0d1234".to_string())
        );
        assert_eq!(
            extract_session_id_from_path("gjc", "/tmp/unrelated_1f9d2a6b9c0d1234.jsonl",),
            None
        );
        assert_eq!(
            extract_session_id_from_path(
                "gjc",
                "/Users/me/.gjc/agent/sessions/v2-scopeid/2026-02-16T10-20-30.000Z_abcd.jsonl",
            ),
            None
        );
    }

    // Store paths and ids below are measured (.omo-parity/facts remote-omp.md, remote-grok.md,
    // remote-droid.md, local-3.md, remote-gjc.md).
    #[test]
    fn session_discovery_extracts_measured_omp_grok_droid_cline_store_paths() {
        // codex: the measured rollout name glues the timestamp to the id.
        assert_eq!(
            extract_session_id_from_path(
                "codex",
                "/Users/indo/.codex/sessions/2026/10/22/rollout-2026-10-22T16-07-46-01a1626f-f0db-75d0-b73c-2372a21d4cae.jsonl",
            ),
            Some("01a1626f-f0db-75d0-b73c-2372a21d4cae".to_string())
        );
        assert_eq!(
            extract_session_id_from_path(
                "codex",
                "/Users/indo/.codex/sessions/2026/10/22/notes.jsonl"
            ),
            None
        );
        assert_eq!(
            extract_session_id_from_path(
                "codex",
                "/Users/indo/.claude/projects/x/rollout-2026-10-22T16-07-46-01a1626f-f0db-75d0-b73c-2372a21d4cae.jsonl",
            ),
            None
        );
        assert_eq!(
            extract_session_id_from_path(
                "omp",
                "/home/indo/.omp/agent/sessions/-agent-parity-facts-work/2026-10-22T07-08-47-832Z_01a16270-e358-7635-88e4-1b2f84460057.jsonl",
            ),
            Some("01a16270-e358-7635-88e4-1b2f84460057".to_string())
        );
        assert_eq!(
            extract_session_id_from_path(
                "omp",
                "/home/indo/.omp/profiles/work/agent/sessions/-agent-parity-facts-work/2026-10-22T07-08-47-832Z_01a16270-e358-7635-88e4-1b2f84460057.jsonl",
            ),
            Some("01a16270-e358-7635-88e4-1b2f84460057".to_string())
        );
        assert_eq!(
            extract_session_id_from_path(
                "omp",
                "/home/indo/.pi/agent/sessions/-x/2026-10-22T07-08-47-832Z_01a16270-e358-7635-88e4-1b2f84460057.jsonl",
            ),
            None
        );

        assert_eq!(
            extract_session_id_from_path(
                "grok",
                "/home/indo/.grok/sessions/%2Fhome%2Findo%2Fagent-parity-facts%2Fgrok%2Fproj/01a16274-a688-7e73-b6fc-434bc7781be4/updates.jsonl",
            ),
            Some("01a16274-a688-7e73-b6fc-434bc7781be4".to_string())
        );
        assert_eq!(
            extract_session_id_from_path("grok", "/home/indo/.grok/sessions/session_search.sqlite"),
            None
        );

        assert_eq!(
            extract_session_id_from_path(
                "droid",
                "/home/indo/.factory/sessions/-home-indo-agent-parity-facts-droid-work/d08d895d-058f-4f86-aa21-48d7dbdcaa9f.jsonl",
            ),
            Some("d08d895d-058f-4f86-aa21-48d7dbdcaa9f".to_string())
        );
        assert_eq!(
            extract_session_id_from_path(
                "droid",
                "/home/indo/.factory/sessions/-home-indo-agent-parity-facts-droid-work/d08d895d-058f-4f86-aa21-48d7dbdcaa9f.settings.json",
            ),
            Some("d08d895d-058f-4f86-aa21-48d7dbdcaa9f".to_string())
        );
        assert_eq!(
            extract_session_id_from_path("droid", "/home/indo/.factory/host.json"),
            None
        );

        assert_eq!(
            extract_session_id_from_path(
                "cline",
                "/Users/indo/.cline/data/sessions/1792653340197_ys4yu/1792653340197_ys4yu.json",
            ),
            Some("1792653340197_ys4yu".to_string())
        );
        assert_eq!(
            extract_session_id_from_path(
                "cline",
                "/Users/indo/.cline/data/sessions/1792653340197_ys4yu/1792653340197_ys4yu.messages.json",
            ),
            Some("1792653340197_ys4yu".to_string())
        );
        assert_eq!(
            extract_session_id_from_path(
                "cline",
                "/Users/indo/.cline/data/sessions/1792653340197_ys4yu/other_ys4yu.json",
            ),
            None
        );
        // gjc mints UUIDv7 ids; the measured file name still parses.
        assert_eq!(
            extract_session_id_from_path(
                "gjc",
                "/home/indo/.gjc/agent/sessions/v2-scope/2026-10-22T07-12-55-764Z_01a16274-abd4-7581-8f9c-22214661ef6a.jsonl",
            ),
            Some("01a16274-abd4-7581-8f9c-22214661ef6a".to_string())
        );
    }

    // Measured on omarchy (grok 1.0.67, no lsof installed): a freshly launched grok holds
    // `<group>/<id>/events.jsonl` open, so the /proc fd walk is how a fresh pane gets its id.
    #[cfg(unix)]
    #[test]
    fn proc_fd_walk_captures_a_fresh_grok_session_from_its_open_events_file() {
        let fd_dir = tempfile::tempdir().expect("fd dir");
        let open = "/home/indo/.grok/sessions/%2Ftmp%2Ffx-grok-tkCR/01a16459-7484-7793-9e7d-90f67df3379f/events.jsonl";
        std::os::unix::fs::symlink("/dev/null", fd_dir.path().join("0")).expect("stdin link");
        std::os::unix::fs::symlink(open, fd_dir.path().join("7")).expect("session link");
        assert_eq!(
            proc_fd_session_id(fd_dir.path(), "grok"),
            Some("01a16459-7484-7793-9e7d-90f67df3379f".to_string())
        );
        assert_eq!(proc_fd_session_id(fd_dir.path(), "droid"), None);
    }

    #[test]
    fn open_file_discovery_rejects_multiple_distinct_sessions_and_accepts_same_session_handles() {
        let first = "76a07aec-16fc-4700-9d83-0726bad9de7f";
        let second = "88b18bfd-270d-4811-ae94-1837cbe0ef80";
        // Same conversation across .db / .db-wal / .db-shm resolves cleanly.
        assert_eq!(
            unique_session_id_from_paths(
                "antigravity",
                [
                    "/dev/null".to_string(),
                    format!("/Users/indo/.gemini/antigravity-cli/conversations/{first}.db"),
                    format!("/Users/indo/.gemini/antigravity-cli/conversations/{first}.db-wal"),
                    format!("/Users/indo/.gemini/antigravity-cli/conversations/{first}.db-shm"),
                ],
            ),
            Some(first.to_string())
        );
        // Two distinct open conversation DBs are ambiguous and must return None rather than
        // binding whichever fd came first.
        assert_eq!(
            unique_session_id_from_paths(
                "antigravity",
                [
                    format!("/Users/indo/.gemini/antigravity-cli/conversations/{first}.db"),
                    format!("/Users/indo/.gemini/antigravity-cli/conversations/{second}.db"),
                ],
            ),
            None
        );
    }

    #[cfg(unix)]
    #[test]
    fn proc_fd_walk_rejects_multiple_distinct_open_sessions() {
        let fd_dir = tempfile::tempdir().expect("fd dir");
        let first = "76a07aec-16fc-4700-9d83-0726bad9de7f";
        let second = "88b18bfd-270d-4811-ae94-1837cbe0ef80";
        std::os::unix::fs::symlink(
            format!("/Users/indo/.gemini/antigravity-cli/conversations/{first}.db"),
            fd_dir.path().join("5"),
        )
        .expect("first link");
        std::os::unix::fs::symlink(
            format!("/Users/indo/.gemini/antigravity-cli/conversations/{first}.db-wal"),
            fd_dir.path().join("6"),
        )
        .expect("first wal link");
        assert_eq!(
            proc_fd_session_id(fd_dir.path(), "antigravity"),
            Some(first.to_string())
        );
        std::os::unix::fs::symlink(
            format!("/Users/indo/.gemini/antigravity-cli/conversations/{second}.db"),
            fd_dir.path().join("7"),
        )
        .expect("second link");
        assert_eq!(proc_fd_session_id(fd_dir.path(), "antigravity"), None);
    }

    #[test]
    fn antigravity_open_file_discovery_resolves_child_and_worker_dbs_to_root() {
        let dir = tempfile::tempdir().expect("temp home");
        let store = dir.path().join(".gemini/antigravity-cli");
        std::fs::create_dir_all(&store).expect("store dir");
        let conn =
            rusqlite::Connection::open(store.join("conversation_summaries.db")).expect("open db");
        conn.execute_batch(
            "CREATE TABLE conversation_summaries (
                conversation_id TEXT PRIMARY KEY,
                parent_conversation_id TEXT NOT NULL DEFAULT '',
                spawner_conversation_id TEXT NOT NULL DEFAULT '',
                non_top_level NUMERIC NOT NULL DEFAULT 0
            );",
        )
        .expect("create table");

        let root_a = "11111111-1111-4111-8111-111111111111";
        let child_a1 = "22222222-2222-4222-8222-222222222222";
        let child_a2 = "33333333-3333-4333-8333-333333333333";
        let grandchild_a = "44444444-4444-4444-8444-444444444444";
        let worker_a = "55555555-5555-4555-8555-555555555555";
        let orphan_child = "66666666-6666-4666-8666-666666666666";
        let root_b = "77777777-7777-4777-8777-777777777777";
        let child_b = "88888888-8888-4888-8888-888888888888";
        let cycle_1 = "99999999-9999-4999-8999-999999999991";
        let cycle_2 = "99999999-9999-4999-8999-999999999992";

        for (id, parent, spawner, non_top) in [
            (root_a, "", "", 0),
            (child_a1, root_a, root_a, 1),
            (child_a2, root_a, root_a, 1),
            (grandchild_a, child_a1, child_a1, 1),
            (worker_a, "", root_a, 1),
            (orphan_child, "", "", 1),
            (root_b, "", "", 0),
            (child_b, root_b, root_b, 1),
            (cycle_1, cycle_2, "", 1),
            (cycle_2, cycle_1, "", 1),
        ] {
            conn.execute(
                "INSERT INTO conversation_summaries VALUES (?1, ?2, ?3, ?4)",
                rusqlite::params![id, parent, spawner, non_top],
            )
            .expect("insert row");
        }
        drop(conn);

        let db_path = |id: &str| {
            store
                .join(format!("conversations/{id}.db"))
                .to_string_lossy()
                .into_owned()
        };

        // A single open child DB resolves to its parent root rather than binding the child.
        assert_eq!(
            unique_session_id_from_paths("antigravity", [db_path(child_a1)]),
            Some(root_a.to_string())
        );
        // Multiple open child/grandchild/worker DBs of the same root collapse to that root even
        // when the parent DB itself is closed.
        assert_eq!(
            unique_session_id_from_paths(
                "antigravity",
                [
                    db_path(child_a1),
                    db_path(child_a2),
                    db_path(grandchild_a),
                    db_path(worker_a),
                    db_path(orphan_child),
                ],
            ),
            Some(root_a.to_string())
        );
        // Open child DBs belonging to different roots stay ambiguous.
        assert_eq!(
            unique_session_id_from_paths("antigravity", [db_path(child_a1), db_path(child_b)]),
            None
        );
        // Orphan non_top_level and cyclic rows are never bound.
        assert_eq!(
            unique_session_id_from_paths("antigravity", [db_path(orphan_child)]),
            None
        );
        assert_eq!(
            unique_session_id_from_paths("antigravity", [db_path(cycle_1)]),
            None
        );

        assert!(!antigravity_is_child_conversation_in_store(&store, root_a));
        assert!(antigravity_is_child_conversation_in_store(&store, child_a1));
        assert!(antigravity_is_child_conversation_in_store(&store, worker_a));
        assert!(antigravity_is_child_conversation_in_store(
            &store,
            orphan_child
        ));
    }

    #[test]
    fn antigravity_open_file_discovery_supports_legacy_parent_only_schema() {
        let dir = tempfile::tempdir().expect("temp home");
        let store = dir.path().join(".gemini/antigravity-cli");
        std::fs::create_dir_all(&store).expect("store dir");
        let conn =
            rusqlite::Connection::open(store.join("conversation_summaries.db")).expect("open db");
        conn.execute_batch(
            "CREATE TABLE conversation_summaries (
                conversation_id TEXT PRIMARY KEY,
                parent_conversation_id TEXT
            );",
        )
        .expect("create legacy table");

        let root = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
        let child = "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb";
        conn.execute(
            "INSERT INTO conversation_summaries VALUES (?1, NULL), (?2, ?1)",
            rusqlite::params![root, child],
        )
        .expect("insert rows");
        drop(conn);

        let child_db = store
            .join(format!("conversations/{child}.db"))
            .to_string_lossy()
            .into_owned();
        assert_eq!(
            unique_session_id_from_paths("antigravity", [child_db]),
            Some(root.to_string())
        );
        assert!(!antigravity_is_child_conversation_in_store(&store, root));
        assert!(antigravity_is_child_conversation_in_store(&store, child));
    }

    #[test]
    fn args_match_agent_recognizes_measured_omp_grok_droid_cline_argv() {
        assert!(args_match_agent("omp", "bun /home/indo/.bun/bin/omp"));
        assert!(args_match_agent(
            "omp",
            "bun /home/indo/.bun/bin/omp --model parity-mock/mock-model --resume 01a16270"
        ));
        assert!(!args_match_agent(
            "omp",
            "bun /home/indo/.bun/install/global/node_modules/@oh-my-pi/pi-coding-agent/dist/cli.js __omp_worker_daemon_broker"
        ));
        assert!(args_match_agent("grok", "/home/indo/.grok/bin/grok"));
        assert!(!args_match_agent("grok", "/home/indo/.grok/bin/agent"));
        assert!(args_match_agent("droid", "droid"));
        assert!(args_match_agent(
            "cline",
            "/Users/indo/.bun/install/global/node_modules/@cline/cli-darwin-arm64/bin/cline --hooks-dir /tmp/parity-cline-hooks.2BXn"
        ));
        assert!(!args_match_agent(
            "cline",
            "/x/@cline/cli-darwin-arm64/bin/cline --cline-hub-daemon --cwd /private/tmp/parity-cline.HDLw --host 127.0.0.1 --port 25463 --pathname /hub"
        ));
    }

    #[test]
    fn resume_id_from_args_reads_measured_resume_argv() {
        assert_eq!(
            resume_id_from_args(
                "grok",
                "/home/indo/.grok/bin/grok --resume 01a16274-a688-7e73-b6fc-434bc7781be4"
            )
            .as_deref(),
            Some("01a16274-a688-7e73-b6fc-434bc7781be4")
        );
        // A grok title is a valid --resume value but not a session id.
        assert_eq!(
            resume_id_from_args("grok", "grok --resume PARITY_TOOL"),
            None
        );
        assert_eq!(
            resume_id_from_args(
                "droid",
                "droid --resume d08d895d-058f-4f86-aa21-48d7dbdcaa9f"
            )
            .as_deref(),
            Some("d08d895d-058f-4f86-aa21-48d7dbdcaa9f")
        );
        assert_eq!(
            resume_id_from_args(
                "cline",
                "/Users/indo/.bun/install/global/node_modules/@cline/cli-darwin-arm64/bin/cline --hooks-dir /tmp/parity-cline-hooks.2BXn --id 1792653340197_ys4yu"
            )
            .as_deref(),
            Some("1792653340197_ys4yu")
        );
        assert_eq!(
            resume_id_from_args("cline", "cline --hooks-dir /tmp/h"),
            None
        );
        // kimi/copilot UUIDs are measured store ids (~/.kimi/sessions/<md5>/<uuid>,
        // ~/.copilot/session-state/<uuid>.jsonl); gjc ids are its 16-hex store suffix.
        assert_eq!(
            resume_id_from_args(
                "kimi",
                "/usr/bin/python3 /x/kimi --session cb340356-2adc-4cbf-acd3-35e6fb6a5a32"
            )
            .as_deref(),
            Some("cb340356-2adc-4cbf-acd3-35e6fb6a5a32")
        );
        assert_eq!(
            resume_id_from_args("kimi", "kimi -S cb340356-2adc-4cbf-acd3-35e6fb6a5a32").as_deref(),
            Some("cb340356-2adc-4cbf-acd3-35e6fb6a5a32")
        );
        assert_eq!(
            resume_id_from_args(
                "copilot",
                "copilot --resume 0538fdd2-a63e-42b6-8405-4588bd776c6c"
            )
            .as_deref(),
            Some("0538fdd2-a63e-42b6-8405-4588bd776c6c")
        );
        // `copilot --resume` alone opens a picker; no id is claimed.
        assert_eq!(resume_id_from_args("copilot", "copilot --resume"), None);
        assert_eq!(
            resume_id_from_args("gjc", "bun /x/gjc --resume 1f9d2a6b9c0d1234").as_deref(),
            Some("1f9d2a6b9c0d1234")
        );
        assert_eq!(resume_id_from_args("gjc", "gjc --resume abcd"), None);
        // remote-crush.md section 1: the npm wrapper and its Go child both carry the resume flag.
        assert_eq!(
            resume_id_from_args(
                "crush",
                "/home/indo/.local/share/mise/installs/node/26.8.1/lib/node_modules/@charmland/crush/bin/crush --session 7f7fbfa62dd136ec"
            )
            .as_deref(),
            Some("7f7fbfa62dd136ec")
        );
        assert_eq!(
            resume_id_from_args("crush", "crush -s 3df112d9-e56f-4f69-b8bb-c58b5d580e89")
                .as_deref(),
            Some("3df112d9-e56f-4f69-b8bb-c58b5d580e89")
        );
        assert_eq!(resume_id_from_args("crush", "crush --session 7f7f"), None);
        assert_eq!(resume_id_from_args("crush", "crush --continue"), None);
        // A bare or non-UUID resume value (the picker, or a search term) names no session.
        assert_eq!(resume_id_from_args("claude", "claude --resume id"), None);
        assert_eq!(resume_id_from_args("claude", "claude --resume"), None);
        // omp, measured on omarchy (bun-launched); Ferryx resumes it by path or by id.
        assert_eq!(
            resume_id_from_args(
                "omp",
                "bun /home/indo/.bun/bin/omp --resume /home/indo/.omp/agent/sessions/-tmp-x/2026-10-23T00-58-57-948Z_01a16644-a81c-76a4-879e-e9857adb0145.jsonl"
            )
            .as_deref(),
            Some("01a16644-a81c-76a4-879e-e9857adb0145")
        );
        assert_eq!(
            resume_id_from_args(
                "omp",
                "bun /home/indo/.bun/bin/omp --resume 01a16644-a81c-76a4-879e-e9857adb0145"
            )
            .as_deref(),
            Some("01a16644-a81c-76a4-879e-e9857adb0145")
        );
        assert_eq!(
            resume_id_from_args("omp", "omp --resume /tmp/elsewhere.jsonl"),
            None
        );
        assert_eq!(
            resume_id_from_args(
                "claude",
                "claude --resume 0f3c9a52-6b1e-4d7a-9c2e-8a4b5d6e7f80"
            )
            .as_deref(),
            Some("0f3c9a52-6b1e-4d7a-9c2e-8a4b5d6e7f80")
        );
        assert_eq!(
            resume_id_from_args(
                "claude",
                "node /x/claude -r 0f3c9a52-6b1e-4d7a-9c2e-8a4b5d6e7f80"
            )
            .as_deref(),
            Some("0f3c9a52-6b1e-4d7a-9c2e-8a4b5d6e7f80")
        );
        assert_eq!(
            resume_id_from_args(
                "claude",
                "claude --session-id 0f3c9a52-6b1e-4d7a-9c2e-8a4b5d6e7f80"
            )
            .as_deref(),
            Some("0f3c9a52-6b1e-4d7a-9c2e-8a4b5d6e7f80")
        );
    }

    #[test]
    fn crush_discovery_binds_the_go_binary_under_its_npm_wrapper() {
        // Measured process tree, remote-crush.md section 1.
        let entries = vec![
            (557000, 1, "/bin/zsh".to_string()),
            (
                557321,
                557000,
                "/home/indo/.local/share/mise/installs/node/26.8.1/bin/node /home/indo/.local/share/mise/installs/node/26.8.1/bin/crush --session 7f7fbfa62dd136ec".to_string(),
            ),
            (
                557375,
                557321,
                "/home/indo/.local/share/mise/installs/node/26.8.1/lib/node_modules/@charmland/crush/bin/crush --session 7f7fbfa62dd136ec".to_string(),
            ),
        ];
        assert_eq!(
            descendant_agent_pid(&entries, 557000, "crush"),
            Some(557375)
        );
        assert!(!args_match_agent(
            "crush",
            "/home/indo/.local/share/mise/installs/node/26.8.1/bin/node /home/indo/.local/share/mise/installs/node/26.8.1/bin/crush"
        ));
    }

    #[test]
    fn parse_ps_entries_preserves_long_args() {
        let stdout = concat!(
            "  100     1 /bin/zsh -l\n",
            "  102   101 bun /Users/x/.bun/install/global/node_modules/omo-ai/bin/omo.js serve --very-long-argument=value\n",
            "invalid line\n",
        );

        assert_eq!(
            parse_ps_entries(stdout),
            vec![
                (100, 1, "/bin/zsh -l".to_string()),
                (
                    102,
                    101,
                    "bun /Users/x/.bun/install/global/node_modules/omo-ai/bin/omo.js serve --very-long-argument=value".to_string(),
                ),
            ]
        );
    }

    #[test]
    fn parse_powershell_process_json_accepts_array_and_single_object() {
        let array = concat!(
            "[",
            r#"{"ProcessId":100,"ParentProcessId":1,"Name":"powershell.exe","CommandLine":"C:\\Windows\\System32\\WindowsPowerShell\\v1.0\\powershell.exe -NoProfile"},"#,
            r#"{"ProcessId":102,"ParentProcessId":101,"Name":"node.exe","CommandLine":"node C:\\Users\\x\\AppData\\Roaming\\npm\\node_modules\\omo-ai\\bin\\omo.js serve"},"#,
            r#"{"ProcessId":103,"ParentProcessId":101,"Name":"System","CommandLine":null}"#,
            "]",
        );

        assert_eq!(
            parse_powershell_process_json(array),
            Some(vec![
                (
                    100,
                    1,
                    r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe -NoProfile"
                        .to_string(),
                ),
                (
                    102,
                    101,
                    r"node C:\Users\x\AppData\Roaming\npm\node_modules\omo-ai\bin\omo.js serve"
                        .to_string(),
                ),
                (103, 101, String::new()),
            ])
        );

        // A one-process table collapses to a bare object instead of an array.
        assert_eq!(
            parse_powershell_process_json(
                r#"{"ProcessId":7,"ParentProcessId":1,"Name":"claude.exe","CommandLine":"claude --resume id"}"#
            ),
            Some(vec![(7, 1, "claude --resume id".to_string())])
        );
    }

    #[test]
    fn parse_powershell_process_json_rejects_non_tables() {
        assert_eq!(parse_powershell_process_json(""), None);
        assert_eq!(parse_powershell_process_json("not json"), None);
        assert_eq!(parse_powershell_process_json(r#"[{"ProcessId":1"#), None);
        assert_eq!(
            parse_powershell_process_json(r#"{"ParentProcessId":1,"CommandLine":"x"}"#),
            None
        );
    }

    #[test]
    fn args_match_agent_recognizes_supported_commands() {
        assert!(args_match_agent(
            "omo",
            "bun /Users/x/.bun/install/global/node_modules/omo-ai/bin/omo.js serve"
        ));
        assert!(args_match_agent(
            "omo",
            "bun /Users/x/senpi/dist/cli.js run"
        ));
        assert!(!args_match_agent("omo", "/usr/local/bin/omo-helper serve"));
        assert!(args_match_agent(
            "omo",
            "/home/user/.local/bin/mhc --session id"
        ));
        assert!(args_match_agent("omo", "C:\\bin\\mhc.exe --session id"));
        assert!(args_match_agent(
            "omo",
            "\"C:\\Program Files\\mhc.exe\" --session id"
        ));
        assert!(!args_match_agent("omo", "/bin/echo mhc --session id"));
        assert!(!args_match_agent("omo", "/bin/mhc-helper --session id"));

        assert!(args_match_agent(
            "claude",
            "/Users/x/.local/bin/claude --resume id"
        ));
        assert!(!args_match_agent("claude", "/bin/sh claude --resume id"));
        assert!(args_match_agent("codex", "/opt/bin/codex --session id"));
        assert!(!args_match_agent("codex", "/opt/bin/codex-helper"));
        assert!(args_match_agent("copilot", "copilot --resume id"));
        assert!(!args_match_agent("copilot", "copilot-agent --resume id"));
        assert!(args_match_agent("kimi", "/usr/local/bin/kimi --session id"));
        assert!(!args_match_agent("kimi", "/usr/local/bin/kimi-cli"));
        assert!(args_match_agent("antigravity", "/Users/x/.local/bin/agy"));
        assert!(args_match_agent("antigravity", "agy --conversation id"));
        assert!(!args_match_agent(
            "antigravity",
            "/usr/local/bin/agy-helper"
        ));
        assert!(!args_match_agent("antigravity", "antigravity"));
        assert!(args_match_agent("opencode", "/usr/local/bin/opencode"));
        assert!(args_match_agent("opencode", "opencode --session id"));
        assert!(args_match_agent("pi", "/Users/x/.bun/bin/pi"));
        assert!(args_match_agent(
            "pi",
            "node /path/@mariozechner/pi-coding-agent/dist/main.js"
        ));
        assert!(args_match_agent("gjc", "/usr/local/bin/gjc"));
        assert!(args_match_agent(
            "gjc",
            "node /Users/x/.npm-global/bin/gjc.js"
        ));
        assert!(!args_match_agent("gjc", "/usr/local/bin/gjc-helper"));
        // Re-explore-4 G2: machine-pane discovery must find the interpreter-launched kimi and gjc
        // processes measured live, or their panes never get an id.
        assert!(args_match_agent(
            "kimi",
            "/Users/indo/.local/share/uv/tools/kimi-cli/bin/python /Users/indo/.local/bin/kimi"
        ));
        assert!(args_match_agent(
            "kimi",
            "/usr/bin/python3.12 /home/x/.local/bin/kimi -S eca66b4f-a89b-4979-9f13-cbe3f35b5991"
        ));
        assert!(!args_match_agent(
            "kimi",
            "/usr/bin/python3 /x/manage.py kimi"
        ));
        assert!(args_match_agent(
            "gjc",
            "bun /home/indo/.local/share/mise/installs/node/26.8.1/bin/gjc --model fakelocal/fake-model"
        ));
        assert!(!args_match_agent("gjc", "bun /x/server.ts gjc"));
        assert!(!args_match_agent("copilot", "node /x/copilot-helper.js"));
        assert!(args_match_agent(
            "cursor",
            "/Applications/Cursor.app/Contents/Resources/app/bin/cursor-agent --resume id"
        ));
        assert!(args_match_agent(
            "cursor-agent",
            "/Applications/Cursor.app/Contents/Resources/app/bin/cursor-agent --resume id"
        ));
        assert!(args_match_agent("cursor", "cursor --resume id"));
        assert!(!args_match_agent("cursor", "cursor-helper --resume id"));
        assert!(!args_match_agent("unknown", "unknown"));
    }

    #[test]
    fn cursor_agent_alias_extracts_cursor_chat_session_id() {
        let id = "123e4567-e89b-12d3-a456-426614174000";
        assert_eq!(
            extract_session_id_from_path(
                "cursor-agent",
                &format!("/Users/x/.cursor/chats/{id}/chat.json")
            ),
            Some(id.to_string())
        );
    }

    #[test]
    fn descendant_agent_pid_finds_omo_beneath_shell_chain() {
        let entries = vec![
            (100, 1, "/bin/zsh -l".to_string()),
            (101, 100, "/bin/zsh -l".to_string()),
            (200, 1, "/bin/zsh -l".to_string()),
            (
                201,
                200,
                "bun /Users/other/omo-ai/bin/omo.js serve".to_string(),
            ),
            (
                102,
                101,
                "bun /Users/x/.bun/install/global/node_modules/omo-ai/bin/omo.js serve".to_string(),
            ),
        ];

        assert_eq!(descendant_agent_pid(&entries, 100, "omo"), Some(102));
        assert_eq!(
            descendant_agent_pid(
                &[
                    (100, 1, "/bin/zsh -l".into()),
                    (101, 100, "/bin/zsh /Users/x/home/omo.js".into())
                ],
                100,
                "omo"
            ),
            Some(101)
        );
    }

    #[test]
    fn only_an_id_missing_from_a_running_agents_arguments_was_learned_after_launch() {
        let started = "0b8b3c1e-7a55-4c0e-9d2f-3f1c2a4b5d6e";
        let switched = "5f0f8f0e-2f38-4d36-8a51-9c6f1f0f7a11";
        let entries = vec![
            (100, 1, "/bin/zsh -l".to_string()),
            (101, 100, format!("claude --resume {started}")),
            (200, 1, "/bin/zsh -l".to_string()),
            (300, 1, format!("claude --resume {started}")),
        ];
        let learned = |root, id| learned_after_launch(&entries, root, "claude", id);
        assert!(learned(100, switched));
        // Its arguments may be all it is known by.
        assert!(!learned(100, started));
        assert!(!learned(200, switched), "the agent left the pane");
        // The agent is the pane's root process.
        assert!(learned(300, switched));
        assert!(!learned(300, started));
    }

    #[test]
    fn descendant_agent_pid_passes_a_launcher_that_reruns_itself_but_not_a_subagent() {
        let mhc = "/Users/x/.local/bin/mhc --session 01a27518-5364-7ee1-a45e-5b828597d008";
        let mut entries = vec![
            (100, 1, "/bin/sh -c mhc".to_string()),
            (101, 100, mhc.to_string()),
            (102, 101, mhc.to_string()),
            (103, 102, mhc.to_string()),
        ];
        assert_eq!(descendant_agent_pid(&entries, 100, "maho"), Some(103));

        entries.push((
            104,
            103,
            "/Users/x/.local/share/mhc/versions/1/mhc -p --mode text".to_string(),
        ));
        assert_eq!(descendant_agent_pid(&entries, 100, "maho"), Some(103));
    }

    #[test]
    fn uuid_from_session_path_extracts_timestamped_omo_session_id() {
        assert_eq!(
            uuid_from_session_path(
                "/Users/indo/.omo/sessions/project/2026-08-31T04-00-20-190Z_01a055f9-a8de-7619-a1f5-81ca62e3d3b1.jsonl",
            ),
            Some("01a055f9-a8de-7619-a1f5-81ca62e3d3b1".to_string())
        );
    }

    #[test]
    fn session_id_from_env_output_reads_pi_session_file() {
        let stdout = concat!(
            "12345 ?? S 0:00.01 bun /Users/x/omo-ai/bin/omo.js serve ",
            "HOME=/Users/indo PATH=/usr/bin:/bin ",
            "PI_SESSION_FILE=/Users/indo/.omo/sessions/orca-lite/2026-08-31T04-00-20-190Z_01a055f9-a8de-7619-a1f5-81ca62e3d3b1.jsonl ",
            "SHELL=/bin/zsh\n",
        );

        assert_eq!(
            session_id_from_env_output("omo", stdout),
            Some("01a055f9-a8de-7619-a1f5-81ca62e3d3b1".to_string())
        );
        assert_eq!(
            session_id_from_env_output("omo", "HOME=/Users/indo PATH=/usr/bin:/bin"),
            None
        );
    }

    #[test]
    fn antigravity_transcript_is_found_only_for_a_conversation_its_store_holds() {
        let home = tempfile::tempdir().unwrap();
        let id = "76a07aec-16fc-4700-9d83-0726bad9de7f";
        assert_eq!(antigravity_transcript(home.path(), id), None);
        let logs = home
            .path()
            .join(".gemini/antigravity-cli/brain")
            .join(id)
            .join(".system_generated/logs");
        std::fs::create_dir_all(&logs).unwrap();
        std::fs::write(logs.join("transcript_full.jsonl"), b"{}\n").unwrap();
        assert_eq!(
            antigravity_transcript(home.path(), id),
            Some(logs.join("transcript_full.jsonl"))
        );
        assert_eq!(antigravity_transcript(home.path(), "../brain"), None);
    }

    #[test]
    fn test_antigravity_last_conversations_parser() {
        let fixture = r#"{
            "/Users/alice/projects/app": "aaaaaaaa-1111-2222-3333-444444444444",
            "/Users/alice/projects": "bbbbbbbb-1111-2222-3333-444444444444",
            "/Users/alice/other": "not-a-uuid",
            "/Users/alice/proj": "cccccccc-1111-2222-3333-444444444444"
        }"#;

        // Exact hit
        assert_eq!(
            find_antigravity_conversation_id(fixture, "/Users/alice/projects/app"),
            Some("aaaaaaaa-1111-2222-3333-444444444444".to_string())
        );

        // Prefix fallback (longest path prefix matches /Users/alice/projects, NOT /Users/alice/proj)
        assert_eq!(
            find_antigravity_conversation_id(fixture, "/Users/alice/projects/app/sub/dir"),
            Some("aaaaaaaa-1111-2222-3333-444444444444".to_string())
        );
        assert_eq!(
            find_antigravity_conversation_id(fixture, "/Users/alice/projects/other-dir"),
            Some("bbbbbbbb-1111-2222-3333-444444444444".to_string())
        );

        // Non-path prefix should not match (/Users/alice/project-foo should not match /Users/alice/projects or /Users/alice/proj)
        assert_eq!(
            find_antigravity_conversation_id(fixture, "/Users/alice/project-foo"),
            None
        );

        // Miss
        assert_eq!(find_antigravity_conversation_id(fixture, "/var/log"), None);

        // Non-UUID value is rejected
        assert_eq!(
            find_antigravity_conversation_id(fixture, "/Users/alice/other"),
            None
        );
    }

    #[test]
    fn antigravity_and_opencode_path_and_argv_discovery_match_process_bound_records() {
        let uuid = "76a07aec-16fc-4700-9d83-0726bad9de7f";
        // Active conversations DB and hook transcript path both parse cleanly.
        assert_eq!(
            extract_session_id_from_path(
                "antigravity",
                &format!("/Users/indo/.gemini/antigravity-cli/conversations/{uuid}.db"),
            ),
            Some(uuid.to_string())
        );
        assert_eq!(
            extract_session_id_from_path(
                "antigravity",
                &format!("/Users/indo/.gemini/antigravity-cli/conversations/{uuid}.db-wal"),
            ),
            Some(uuid.to_string())
        );
        assert_eq!(
            extract_session_id_from_path(
                "antigravity",
                &format!("/Users/indo/.gemini/antigravity-cli/brain/{uuid}/.system_generated/logs/transcript_full.jsonl"),
            ),
            Some(uuid.to_string())
        );
        // Historical brain directories held open by agy must NEVER match as the live session.
        assert_eq!(
            extract_session_id_from_path(
                "antigravity",
                &format!("/Users/indo/.gemini/antigravity-cli/brain/{uuid}"),
            ),
            None
        );
        assert_eq!(
            extract_session_id_from_path(
                "antigravity",
                "/Users/indo/.gemini/antigravity-cli/conversations/not-a-uuid.db",
            ),
            None
        );

        // Resume argv parsing for antigravity (`--conversation=` and `--conversation `), opencode
        // (`ses_...`), and pi (`--session <transcript-path>`).
        assert_eq!(
            resume_id_from_args("antigravity", &format!("agy --conversation={uuid}")),
            Some(uuid.to_string())
        );
        assert_eq!(
            resume_id_from_args(
                "antigravity",
                &format!("/Users/x/.local/bin/agy --conversation {uuid}")
            ),
            Some(uuid.to_string())
        );
        assert_eq!(
            resume_id_from_args("opencode", "opencode --session ses_1234567890abcdef"),
            Some("ses_1234567890abcdef".to_string())
        );
        assert_eq!(
            resume_id_from_args("opencode", "opencode -s ses_1234567890abcdef"),
            Some("ses_1234567890abcdef".to_string())
        );
        assert_eq!(
            resume_id_from_args("opencode", "opencode --session not-a-session"),
            None
        );
        assert_eq!(
            resume_id_from_args(
                "pi",
                &format!("pi --session /Users/me/.pi/agent/sessions/--repo--/2026-10-22T07-00-00Z_{uuid}.jsonl"),
            ),
            Some(uuid.to_string())
        );
    }

    #[test]
    fn session_discovery_extracts_pi_session_path() {
        let id = "12345678-1234-1234-1234-123456789abc";
        assert_eq!(
            extract_session_id_from_path(
                "pi",
                &format!("/Users/me/.pi/agent/sessions/--some-path--/2026-09-02T16-00-00-000Z_{id}.jsonl")
            ),
            Some(id.to_string())
        );
        assert_eq!(
            extract_session_id_from_path("pi", "/tmp/unrelated.jsonl"),
            None
        );
    }

    /// The measured senpi transcript (facts/local-1.md:341-344, facts/local.md:34).
    const SENPI_MEASURED_PATH: &str = "/Users/indo/.senpi/agent/sessions/--private-tmp-parity-pi.tqp0--/2026-10-22T07-24-18-316Z_01a1627f-160c-731c-9a7c-2069a9dd8b54.jsonl";

    #[test]
    fn pi_discovery_reads_the_measured_senpi_store() {
        let id = "01a1627f-160c-731c-9a7c-2069a9dd8b54";
        let no_env = |_: &str| None;
        assert_eq!(
            pi_session_id_from_path(SENPI_MEASURED_PATH, no_env),
            Some(id.to_string())
        );
        // Windows separators normalise to the same marker.
        let windows = SENPI_MEASURED_PATH
            .replace("/Users/indo", r"C:\Users\indo")
            .replace('/', r"\");
        assert_eq!(
            extract_session_id_from_path("pi", &windows),
            Some(id.to_string())
        );
        // A senpi sibling that is not a session store carries no pi session.
        assert_eq!(
            pi_session_id_from_path(
                &format!("/Users/indo/.senpi/agent/runtime/{id}.jsonl"),
                no_env
            ),
            None
        );
    }

    #[test]
    fn pi_discovery_honours_senpi_coding_agent_dir() {
        // The functional measured run used SENPI_CODING_AGENT_DIR=$HOME/.omo/agent
        // (facts/local-1.md:341-344): the transcript sits under that root, not ~/.senpi.
        let id = "01a16281-1b66-764d-87a3-4ea9321c5bd8";
        let path = format!("/srv/agent-root/sessions/--private-tmp-parity-pi.tqp0--/2026-10-22T07-26-30-758Z_{id}.jsonl");
        let root = OsString::from("/srv/agent-root/");
        let with_env = |key: &str| (key == "SENPI_CODING_AGENT_DIR").then(|| root.clone());
        assert_eq!(
            pi_session_id_from_path(&path, with_env),
            Some(id.to_string())
        );
        assert_eq!(
            pi_session_id_from_path(&path, |_: &str| None),
            None,
            "no marker, no override"
        );
        let other = OsString::from("/srv/agent-rootless");
        assert_eq!(
            pi_session_id_from_path(&path, |key: &str| (key == "SENPI_CODING_AGENT_DIR")
                .then(|| other.clone())),
            None
        );
    }

    #[test]
    fn pi_cwd_fallback_searches_senpi_then_upstream_roots() {
        let home = tempfile::tempdir().unwrap();
        let home_os = home.path().as_os_str().to_os_string();
        let roots = pi_session_roots(|key: &str| (key == "HOME").then(|| home_os.clone()));
        assert_eq!(
            roots,
            vec![
                home.path().join(".senpi/agent/sessions"),
                home.path().join(".pi/agent/sessions")
            ]
        );
        let custom = home.path().join("custom");
        let custom_os = custom.as_os_str().to_os_string();
        let overridden = pi_session_roots(|key: &str| match key {
            "HOME" => Some(home_os.clone()),
            "SENPI_CODING_AGENT_DIR" => Some(custom_os.clone()),
            _ => None,
        });
        assert_eq!(overridden.first(), Some(&custom.join("sessions")));
        assert!(overridden.contains(&home.path().join(".senpi/agent/sessions")));

        let cwd = "/private/tmp/parity-pi.tqp0";
        let id = "01a1627f-160c-731c-9a7c-2069a9dd8b54";
        let dir = home
            .path()
            .join(".senpi/agent/sessions")
            .join(encode_pi_safe_path(cwd));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join(format!("2026-10-22T07-24-18-316Z_{id}.jsonl")),
            "{}\n",
        )
        .unwrap();
        assert_eq!(
            pi_session_id_from_session_dirs(&roots, cwd),
            Some(id.to_string())
        );
        // Upstream pi alone (no senpi root) still resolves.
        let upstream_id = "12345678-1234-1234-1234-123456789abc";
        let upstream = home
            .path()
            .join(".pi/agent/sessions")
            .join(encode_pi_safe_path(cwd));
        std::fs::create_dir_all(&upstream).unwrap();
        std::fs::write(
            upstream.join(format!("2026-09-02T16-00-00-000Z_{upstream_id}.jsonl")),
            "{}\n",
        )
        .unwrap();
        assert_eq!(
            pi_session_id_from_session_dirs(&roots[1..], cwd),
            Some(upstream_id.to_string())
        );
    }

    #[test]
    fn opencode_session_list_json_parser_matches_cwd() {
        let fixture = r#"[
            {
                "id": "ses_f9d2d353affewnpwvJ0rOcNZls",
                "title": "New session",
                "updated": 1788364377094,
                "created": 1788364376773,
                "directory": "/Users/indo/code/project/orca-lite"
            },
            {
                "id": "ses_other1234567890abcdef",
                "title": "Other",
                "updated": 1788360000000,
                "created": 1788360000000,
                "directory": "/Users/indo/code/other"
            }
        ]"#;

        assert_eq!(
            parse_opencode_session_list_json(fixture, "/Users/indo/code/project/orca-lite"),
            Some("ses_f9d2d353affewnpwvJ0rOcNZls".to_string())
        );
        assert_eq!(
            parse_opencode_session_list_json(fixture, "/Users/indo/code/other/sub"),
            Some("ses_other1234567890abcdef".to_string())
        );
        assert_eq!(
            parse_opencode_session_list_json(fixture, "/var/empty"),
            None
        );
    }

    #[test]
    fn test_encode_pi_safe_path() {
        assert_eq!(
            encode_pi_safe_path("/Users/indo/code/project/orca-lite"),
            "--Users-indo-code-project-orca-lite--"
        );
        assert_eq!(
            encode_pi_safe_path("/Users/indo/code/project/orca-lite/"),
            "--Users-indo-code-project-orca-lite--"
        );
        assert_eq!(
            encode_pi_safe_path(r"C:\Users\indo\project"),
            "--C--Users-indo-project--"
        );
    }

    #[test]
    fn opencode_session_id_validation() {
        assert!(is_valid_opencode_session_id(
            "ses_f9d2d353affewnpwvJ0rOcNZls"
        ));
        assert!(is_valid_opencode_session_id("ses_1234567"));
        assert!(!is_valid_opencode_session_id("invalid_id"));
        assert!(!is_valid_opencode_session_id("ses_"));
        assert!(!is_valid_opencode_session_id("ses_has space"));
        assert!(!is_valid_opencode_session_id("ses_has;semi"));
    }

    #[test]
    fn opencode_session_id_from_sqlite_reads_in_process_and_handles_quotes() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("opencode.db");
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        conn.execute_batch("CREATE TABLE session(id TEXT, directory TEXT, time_updated INTEGER);")
            .unwrap();
        let tricky_cwd = "/tmp/o'brien/project";
        conn.execute(
            "INSERT INTO session VALUES('ses_older123456', ?1, 100)",
            [tricky_cwd],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO session VALUES('ses_newer654321', ?1, 200)",
            [tricky_cwd],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO session VALUES('invalid_latest', ?1, 300)",
            [tricky_cwd],
        )
        .unwrap();
        // Latest row has an invalid session id, so `LIMIT 1` returns it and validation rejects it.
        assert_eq!(opencode_session_id_from_sqlite(&db_path, tricky_cwd), None);
        conn.execute("DELETE FROM session WHERE id = 'invalid_latest'", [])
            .unwrap();
        assert_eq!(
            opencode_session_id_from_sqlite(&db_path, tricky_cwd),
            Some("ses_newer654321".to_string())
        );
        assert_eq!(
            opencode_session_id_from_sqlite(&db_path, "/tmp/missing"),
            None
        );
    }

    #[test]
    #[ignore = "10WH benchmark"]
    fn bench_10wh_opencode_discovery_sqlite_50_probes() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("opencode.db");
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE session(id TEXT, directory TEXT, time_updated INTEGER);
             CREATE INDEX idx_session_dir_updated ON session(directory, time_updated DESC);",
        )
        .unwrap();
        for i in 0..1_000i64 {
            conn.execute(
                "INSERT INTO session VALUES(?1, ?2, ?3)",
                rusqlite::params![format!("ses_bench{i:06}"), format!("/tmp/proj_{i}"), i],
            )
            .unwrap();
        }
        let start = std::time::Instant::now();
        for i in 0..50i64 {
            let found = opencode_session_id_from_sqlite(&db_path, &format!("/tmp/proj_{i}"));
            assert!(found.is_some());
        }
        let elapsed_ms = start.elapsed().as_secs_f64() * 1000.0;
        println!(
            "10WH_BENCH opencode_discovery_sqlite_50_probes total_ms={elapsed_ms:.3} per_probe_ms={:.4}",
            elapsed_ms / 50.0
        );
    }
}
