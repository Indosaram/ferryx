//! Claude quota readings: an opt-in hidden `/usage` probe and a passive statusLine parser.
//!
//! The hidden probe never runs unless the profile's `claude_usage_probe_opt_in` is set (default
//! off): without it [`probe_with`] returns `ProbeDisabled` before spawning anything. When it runs
//! it is bounded like the Codex probe (one per profile, one per [`CLAUDE_PROBE_CADENCE_MS`],
//! [`CLAUDE_PROBE_TIMEOUT`]) and it never answers a prompt: any auth, trust-folder, consent or
//! sign-in screen kills the hidden PTY at once and records
//! `ProbeBlocked { reason: "INTERACTIVE_PROMPT_REQUIRED" }`.
//!
//! [`parse_status_line`] reads the rate limits Claude hands a statusLine command during ordinary
//! sessions, so readings arrive even while the hidden probe is off.
use std::ffi::OsString;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::sync::LazyLock;
use std::time::{Duration, Instant};

use regex::Regex;
use serde_json::Value;

use super::probe_codex::epoch_ms;
use super::{
    AccountError, AccountProvider, AgentAccountProfile, AgentAccountStore, ProbeGate,
    QuotaSnapshot, QuotaStatus,
};

pub const CLAUDE_PROBE_CADENCE_MS: u64 = 900_000;
pub const CLAUDE_PROBE_TIMEOUT: Duration = Duration::from_secs(25);
pub const INTERACTIVE_PROMPT_REQUIRED: &str = "INTERACTIVE_PROMPT_REQUIRED";
const USAGE_COMMAND: &[u8] = b"/usage\r";
/// How long the probe waits for quiet output before it types `/usage` into a started session.
const IDLE_WAIT: Duration = Duration::from_millis(400);
/// The most screen text kept while scanning; older output is dropped.
const MAX_SCREEN_BYTES: usize = 256 * 1024;
#[cfg_attr(not(unix), allow(dead_code))]
const SETTINGS_FILE: &str = ".ferryx-usage-probe-settings.json";
#[cfg_attr(not(unix), allow(dead_code))]
const STATUS_CAPTURE_FILE: &str = ".ferryx-usage-probe-statusline.json";
#[cfg(windows)]
const DEFAULT_PROGRAM: &str = "claude.exe";
#[cfg(not(windows))]
const DEFAULT_PROGRAM: &str = "claude";

/// Lower-case phrases of screens that need a person: trust-folder, sign-in, auth, onboarding and
/// consent dialogs. Seeing any of them stops the probe; it never answers.
const INTERACTIVE_PROMPTS: &[&str] = &[
    "do you trust the files in this folder",
    "trust this folder",
    "yes, proceed",
    "select login method",
    "sign in with",
    "sign in to",
    "please run /login",
    "run /login",
    "invalid api key",
    "paste code here",
    "browser didn't open",
    "choose the text style",
    "do you want to use this api key",
    "terms of service",
    "accept the terms",
    "i accept",
    "consent",
    "press enter to continue",
];

static GATE: LazyLock<ProbeGate> = LazyLock::new(ProbeGate::new);
static ANSI: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\x1b\[[0-9;?<=>]*[ -/]*[@-~]|\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)|\x1b[@-Z\\-_]")
        .expect("valid ANSI regex")
});
static USED_PCT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(\d{1,3}(?:\.\d+)?)\s*%\s*used").expect("valid usage regex"));

/// One read from the hidden PTY.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PtyRecv {
    Output(Vec<u8>),
    /// Nothing arrived within the wait.
    Idle,
    /// The process exited or the PTY closed.
    Closed,
}

/// The hidden terminal the probe drives. Implemented over `portable_pty` (ConPTY on Windows) and
/// by test fixtures.
pub trait ProbePty {
    fn send(&mut self, bytes: &[u8]) -> std::io::Result<()>;
    fn recv(&mut self, wait: Duration) -> PtyRecv;
    /// Ends the process now. Idempotent.
    fn kill(&mut self);
}

/// What the probe starts: `program args...` in `home` with `CLAUDE_CONFIG_DIR=home`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClaudeProbeLaunch {
    pub program: OsString,
    pub args: Vec<OsString>,
    pub home: PathBuf,
}

pub type PtySpawner<'a> = &'a dyn Fn(&ClaudeProbeLaunch) -> std::io::Result<Box<dyn ProbePty>>;

/// Probes `profile` (opted-in Claude profiles only) with its managed `home`.
pub fn probe(profile: &AgentAccountProfile, home: &Path, now_ms: u64) -> QuotaSnapshot {
    probe_with(
        profile,
        home,
        now_ms,
        &GATE,
        CLAUDE_PROBE_TIMEOUT,
        &spawn_hidden_pty,
    )
}

pub fn probe_with(
    profile: &AgentAccountProfile,
    home: &Path,
    now_ms: u64,
    gate: &ProbeGate,
    timeout: Duration,
    spawn: PtySpawner<'_>,
) -> QuotaSnapshot {
    let previous = profile.last_quota.as_ref();
    if !profile.claude_usage_probe_opt_in || !profile.enabled {
        return QuotaSnapshot::carrying(previous, QuotaStatus::ProbeDisabled, now_ms);
    }
    if profile.provider != AccountProvider::Claude {
        return QuotaSnapshot::carrying(
            previous,
            QuotaStatus::ProbeError {
                code: "PROVIDER_MISMATCH".into(),
            },
            now_ms,
        );
    }
    let Ok(_ticket) = gate.try_begin(&profile.id, now_ms, CLAUDE_PROBE_CADENCE_MS) else {
        return previous.map_or_else(
            || QuotaSnapshot::unknown(now_ms),
            |snapshot| snapshot.effective(now_ms, CLAUDE_PROBE_CADENCE_MS),
        );
    };
    let capture = StatusCapture::prepare(home);
    let launch = ClaudeProbeLaunch {
        program: DEFAULT_PROGRAM.into(),
        args: capture
            .as_ref()
            .map(StatusCapture::args)
            .unwrap_or_default(),
        home: home.to_path_buf(),
    };
    let outcome = match spawn(&launch) {
        Ok(mut pty) => {
            let outcome =
                drive_usage_probe(pty.as_mut(), Instant::now() + timeout, IDLE_WAIT, now_ms);
            pty.kill();
            outcome
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            Err(QuotaStatus::ProbeError {
                code: "CLAUDE_NOT_FOUND".into(),
            })
        }
        Err(_) => Err(QuotaStatus::ProbeError {
            code: "CLAUDE_SPAWN_FAILED".into(),
        }),
    };
    let captured = capture.and_then(|capture| capture.finish(now_ms));
    match outcome {
        Ok(snapshot) => snapshot,
        Err(blocked @ QuotaStatus::ProbeBlocked { .. }) => {
            QuotaSnapshot::carrying(previous, blocked, now_ms)
        }
        Err(status) => {
            captured.unwrap_or_else(|| QuotaSnapshot::carrying(previous, status, now_ms))
        }
    }
}

/// Drives one hidden session: waits for the started session to go quiet, types `/usage`, and
/// reads until the usage screen parses or `deadline` passes. An interactive prompt at any point
/// kills the PTY and returns `ProbeBlocked`; nothing is ever typed into a prompt.
pub fn drive_usage_probe(
    pty: &mut dyn ProbePty,
    deadline: Instant,
    idle_wait: Duration,
    now_ms: u64,
) -> Result<QuotaSnapshot, QuotaStatus> {
    let mut screen = String::new();
    let mut usage_from: Option<usize> = None;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            pty.kill();
            return Err(QuotaStatus::ProbeError {
                code: "PROBE_TIMEOUT".into(),
            });
        }
        match pty.recv(remaining.min(idle_wait)) {
            PtyRecv::Output(bytes) => {
                screen.push_str(&visible_text(&String::from_utf8_lossy(&bytes)));
                if screen.len() > MAX_SCREEN_BYTES {
                    let cut = screen.len() - MAX_SCREEN_BYTES;
                    let cut = (cut..screen.len())
                        .find(|index| screen.is_char_boundary(*index))
                        .unwrap_or(screen.len());
                    screen.drain(..cut);
                    usage_from = usage_from.map(|from| from.saturating_sub(cut));
                }
                if detect_interactive_prompt(&screen).is_some() {
                    pty.kill();
                    return Err(QuotaStatus::ProbeBlocked {
                        reason: INTERACTIVE_PROMPT_REQUIRED.into(),
                    });
                }
                if let Some(from) = usage_from {
                    if let Some(snapshot) = parse_usage_screen(&screen[from..], now_ms) {
                        return Ok(snapshot);
                    }
                }
            }
            PtyRecv::Idle => {
                if usage_from.is_none() && !screen.trim().is_empty() {
                    if pty.send(USAGE_COMMAND).is_err() {
                        pty.kill();
                        return Err(QuotaStatus::ProbeError {
                            code: "CLAUDE_EXITED".into(),
                        });
                    }
                    usage_from = Some(screen.len());
                }
            }
            PtyRecv::Closed => {
                return Err(QuotaStatus::ProbeError {
                    code: "CLAUDE_EXITED".into(),
                })
            }
        }
    }
}

/// Terminal output with escape sequences removed and lower-cased, for matching.
fn visible_text(raw: &str) -> String {
    ANSI.replace_all(raw, "").to_lowercase()
}

/// The prompt phrase found in `screen` (already visible text), if any.
pub fn detect_interactive_prompt(screen: &str) -> Option<&'static str> {
    let normalized = screen.split_whitespace().collect::<Vec<_>>().join(" ");
    INTERACTIVE_PROMPTS
        .iter()
        .copied()
        .find(|phrase| normalized.contains(phrase))
}

fn used_after(text: &str, header: &str) -> Option<f64> {
    let start = text.find(header)? + header.len();
    let section = &text[start..];
    let end = section.find("current ").unwrap_or(section.len());
    USED_PCT
        .captures(&section[..end])
        .and_then(|captures| captures[1].parse::<f64>().ok())
        .map(|used| (100.0 - used).clamp(0.0, 100.0))
}

/// The `/usage` screen: "Current session ... N% used" and "Current week (all models) ... M% used".
/// A screen without the session line is not parsed (a partial redraw is not a reading).
pub fn parse_usage_screen(text: &str, now_ms: u64) -> Option<QuotaSnapshot> {
    let text = visible_text(text);
    let five_hour = used_after(&text, "current session")?;
    let weekly = used_after(&text, "current week (all models)")
        .or_else(|| used_after(&text, "current week"));
    Some(QuotaSnapshot {
        five_hour_remaining_pct: Some(five_hour),
        weekly_remaining_pct: weekly,
        resets_at_ms: None,
        weekly_resets_at_ms: None,
        sampled_at_ms: now_ms,
        status: QuotaStatus::Fresh,
    })
}

fn window_remaining(window: &Value) -> Option<f64> {
    let remaining = ["remaining_percentage", "remainingPercentage"]
        .iter()
        .find_map(|name| window.get(*name).and_then(Value::as_f64))
        .or_else(|| {
            [
                "used_percentage",
                "usedPercentage",
                "utilization",
                "used_percent",
            ]
            .iter()
            .find_map(|name| window.get(*name).and_then(Value::as_f64))
            .map(|used| 100.0 - used)
        })?;
    remaining.is_finite().then(|| remaining.clamp(0.0, 100.0))
}

fn window_reset(window: &Value) -> Option<u64> {
    ["resets_at", "resetsAt"]
        .iter()
        .find_map(|name| window.get(*name))
        .and_then(epoch_ms)
}

/// The rate limits in one statusLine input (the JSON Claude writes to a statusLine command's
/// stdin): `rate_limits.five_hour` and `rate_limits.seven_day`. `None` when it carries neither.
pub fn parse_status_line(input: &Value, now_ms: u64) -> Option<QuotaSnapshot> {
    let limits = input
        .get("rate_limits")
        .or_else(|| input.get("rateLimits"))?;
    let five_hour = limits.get("five_hour").or_else(|| limits.get("fiveHour"));
    let weekly = ["seven_day", "sevenDay", "weekly"]
        .iter()
        .find_map(|name| limits.get(*name));
    let snapshot = QuotaSnapshot {
        five_hour_remaining_pct: five_hour.and_then(window_remaining),
        weekly_remaining_pct: weekly.and_then(window_remaining),
        resets_at_ms: five_hour.and_then(window_reset),
        weekly_resets_at_ms: weekly.and_then(window_reset),
        sampled_at_ms: now_ms,
        status: QuotaStatus::Fresh,
    };
    snapshot.has_numbers().then_some(snapshot)
}

/// Stores a passive statusLine reading for a Claude profile. Blocking (store write).
pub fn ingest_status_line(
    store: &AgentAccountStore,
    account_id: &str,
    input: &Value,
    now_ms: u64,
) -> Result<Option<QuotaSnapshot>, AccountError> {
    let profile = store.profile(account_id)?;
    if profile.provider != AccountProvider::Claude {
        return Err(AccountError::ProviderMismatch);
    }
    let Some(snapshot) = parse_status_line(input, now_ms) else {
        return Ok(None);
    };
    store.record_quota(account_id, snapshot.clone())?;
    Ok(Some(snapshot))
}

/// A temporary `--settings` file whose statusLine command copies Claude's statusLine input into
/// the managed home, removed again after the probe. Unix only: a Windows statusLine command runs
/// under a shell Ferryx cannot assume, so the probe there relies on the `/usage` screen alone.
#[cfg_attr(not(unix), allow(dead_code))]
struct StatusCapture {
    settings: PathBuf,
    output: PathBuf,
}

impl StatusCapture {
    #[cfg(unix)]
    fn prepare(home: &Path) -> Option<Self> {
        let settings = home.join(SETTINGS_FILE);
        let output = home.join(STATUS_CAPTURE_FILE);
        let quoted = format!("'{}'", output.to_string_lossy().replace('\'', r"'\''"));
        let body = serde_json::json!({ "statusLine": { "type": "command", "command": format!("cat > {quoted}") } });
        let _ = std::fs::remove_file(&output);
        let mut options = std::fs::OpenOptions::new();
        std::os::unix::fs::OpenOptionsExt::mode(
            options.write(true).create(true).truncate(true),
            0o600,
        );
        let mut file = options.open(&settings).ok()?;
        file.write_all(body.to_string().as_bytes()).ok()?;
        Some(Self { settings, output })
    }

    #[cfg(not(unix))]
    fn prepare(_home: &Path) -> Option<Self> {
        None
    }

    fn args(&self) -> Vec<OsString> {
        vec!["--settings".into(), self.settings.clone().into_os_string()]
    }

    fn finish(self, now_ms: u64) -> Option<QuotaSnapshot> {
        let captured = std::fs::read(&self.output).ok();
        let _ = std::fs::remove_file(&self.settings);
        let _ = std::fs::remove_file(&self.output);
        let input: Value = serde_json::from_slice(&captured?).ok()?;
        parse_status_line(&input, now_ms)
    }
}

/// A hidden PTY over `portable_pty` (a pseudo-terminal on Unix, ConPTY on Windows). Never
/// registered as a session: nothing outside the probe can see or type into it.
struct HiddenPty {
    child: Option<Box<dyn portable_pty::Child + Send + Sync>>,
    writer: Box<dyn Write + Send>,
    output: Receiver<Vec<u8>>,
    _master: Box<dyn portable_pty::MasterPty + Send>,
}

fn io_error(error: anyhow::Error) -> std::io::Error {
    let kind = error
        .downcast_ref::<std::io::Error>()
        .map_or(std::io::ErrorKind::Other, std::io::Error::kind);
    std::io::Error::new(kind, error.to_string())
}

/// Wraps a Windows `.cmd`/`.bat` shim invocation in `powershell.exe -EncodedCommand` so
/// paths containing spaces, parentheses (`Program Files (x86)`), or `cmd.exe` metacharacters
/// (`&`, `|`, `<`, `>`, `^`, `%`) never break or inject commands through `ArgvQuote`.
#[cfg(any(windows, test))]
fn wrap_windows_batch_shim(full: &Path, args: &[OsString]) -> (OsString, Vec<OsString>) {
    let ps_quote = |value: &str| format!("'{}'", value.replace('\'', "''"));
    let mut script = format!("& {}", ps_quote(&full.to_string_lossy()));
    for arg in args {
        script.push(' ');
        script.push_str(&ps_quote(&arg.to_string_lossy()));
    }
    let encoded = ferryx_foundation::util::powershell_encoded_command(&script);
    let powershell = std::env::var_os("SystemRoot")
        .filter(|root| !root.is_empty())
        .map(PathBuf::from)
        .map(|root| {
            root.join("System32")
                .join("WindowsPowerShell")
                .join("v1.0")
                .join("powershell.exe")
        })
        .filter(|candidate| candidate.is_file())
        .map(PathBuf::into_os_string)
        .unwrap_or_else(|| OsString::from("powershell.exe"));
    (
        powershell,
        vec![
            OsString::from("-NoProfile"),
            OsString::from("-NonInteractive"),
            OsString::from("-EncodedCommand"),
            OsString::from(encoded),
        ],
    )
}

/// Resolves the Claude executable on Windows, supporting native `claude.exe` as well as npm
/// global shims (`claude.cmd` / `claude.bat`) which `CreateProcessW` cannot launch directly.
#[cfg(any(windows, test))]
fn resolve_windows_claude_in_paths(
    program: &OsString,
    args: &[OsString],
    path_var: Option<&std::ffi::OsStr>,
) -> Option<(OsString, Vec<OsString>)> {
    let raw = Path::new(program);
    let candidate_names: Vec<String> = if raw.extension().is_some() {
        let stem = raw.file_stem().and_then(|s| s.to_str()).unwrap_or("claude");
        vec![
            program.to_string_lossy().into_owned(),
            format!("{stem}.cmd"),
            format!("{stem}.bat"),
        ]
    } else {
        let name = program.to_string_lossy();
        vec![
            format!("{name}.exe"),
            format!("{name}.cmd"),
            format!("{name}.bat"),
        ]
    };

    let dirs: Vec<PathBuf> = if raw.components().count() > 1 {
        raw.parent()
            .map(|p| vec![p.to_path_buf()])
            .unwrap_or_default()
    } else {
        path_var
            .map(|p| {
                std::env::split_paths(p)
                    .filter(|d| !d.as_os_str().is_empty())
                    .collect()
            })
            .unwrap_or_default()
    };

    // Preserve Windows PATH directory precedence: check `.exe > .cmd > .bat` within each dir.
    for dir in &dirs {
        for name in &candidate_names {
            let candidate_name = Path::new(name)
                .file_name()
                .unwrap_or_else(|| std::ffi::OsStr::new(name));
            let full = dir.join(candidate_name);
            if full.is_file() {
                let is_batch = full
                    .extension()
                    .and_then(|ext| ext.to_str())
                    .is_some_and(|ext| {
                        ext.eq_ignore_ascii_case("cmd") || ext.eq_ignore_ascii_case("bat")
                    });
                if is_batch {
                    return Some(wrap_windows_batch_shim(&full, args));
                }
                return Some((full.into_os_string(), args.to_vec()));
            }
        }
    }
    None
}

fn spawn_hidden_pty(launch: &ClaudeProbeLaunch) -> std::io::Result<Box<dyn ProbePty>> {
    use portable_pty::{native_pty_system, CommandBuilder, PtySize};
    #[cfg(windows)]
    let (resolved_program, resolved_args) = resolve_windows_claude_in_paths(
        &launch.program,
        &launch.args,
        std::env::var_os("PATH").as_deref(),
    )
    .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::NotFound, "claude not found on PATH"))?;
    #[cfg(not(windows))]
    let (resolved_program, resolved_args) = (launch.program.clone(), launch.args.clone());

    let pair = native_pty_system()
        .openpty(PtySize {
            rows: 40,
            cols: 120,
            pixel_width: 0,
            pixel_height: 0,
        })
        .map_err(io_error)?;
    let mut command = CommandBuilder::new(&resolved_program);
    command.args(&resolved_args);
    command.cwd(&launch.home);
    command.env("CLAUDE_CONFIG_DIR", &launch.home);
    let child = pair.slave.spawn_command(command).map_err(io_error)?;
    drop(pair.slave);
    let mut reader = pair.master.try_clone_reader().map_err(io_error)?;
    let writer = pair.master.take_writer().map_err(io_error)?;
    let (sender, output) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut buffer = [0u8; 8192];
        loop {
            match reader.read(&mut buffer) {
                Ok(0) | Err(_) => break,
                Ok(read) => {
                    if sender.send(buffer[..read].to_vec()).is_err() {
                        break;
                    }
                }
            }
        }
    });
    Ok(Box::new(HiddenPty {
        child: Some(child),
        writer,
        output,
        _master: pair.master,
    }))
}

impl ProbePty for HiddenPty {
    fn send(&mut self, bytes: &[u8]) -> std::io::Result<()> {
        self.writer.write_all(bytes)?;
        self.writer.flush()
    }

    fn recv(&mut self, wait: Duration) -> PtyRecv {
        match self.output.recv_timeout(wait) {
            Ok(bytes) => PtyRecv::Output(bytes),
            Err(RecvTimeoutError::Timeout) => PtyRecv::Idle,
            Err(RecvTimeoutError::Disconnected) => PtyRecv::Closed,
        }
    }

    fn kill(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            // Reaped off the probe's thread so a slow exit never extends the probe's bound.
            std::thread::spawn(move || {
                let _ = child.wait();
            });
        }
    }
}

impl Drop for HiddenPty {
    fn drop(&mut self) {
        self.kill();
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::collections::VecDeque;

    use super::*;

    #[derive(Default)]
    struct FakePty {
        script: VecDeque<PtyRecv>,
        sent: Vec<Vec<u8>>,
        killed: bool,
    }

    impl FakePty {
        fn with(script: Vec<PtyRecv>) -> Self {
            Self {
                script: script.into(),
                ..Self::default()
            }
        }
    }

    impl ProbePty for FakePty {
        fn send(&mut self, bytes: &[u8]) -> std::io::Result<()> {
            self.sent.push(bytes.to_vec());
            Ok(())
        }

        fn recv(&mut self, _wait: Duration) -> PtyRecv {
            self.script.pop_front().unwrap_or(PtyRecv::Closed)
        }

        fn kill(&mut self) {
            self.killed = true;
        }
    }

    fn output(text: &str) -> PtyRecv {
        PtyRecv::Output(text.as_bytes().to_vec())
    }

    fn claude_profile(opt_in: bool) -> AgentAccountProfile {
        AgentAccountProfile {
            id: "c1".into(),
            provider: AccountProvider::Claude,
            label: "c1".into(),
            enabled: true,
            claude_usage_probe_opt_in: opt_in,
            home_dir_name: "c1".into(),
            created_at_ms: 0,
            last_quota: None,
            quota_blocked_until_ms: None,
        }
    }

    const USAGE_SCREEN: &str = "\x1b[1m Current session\x1b[0m\r\n \u{2588}\u{2588}  14% used\r\n Resets 3pm\r\n\r\n Current week (all models)\r\n \u{2588}  40% used\r\n";

    #[test]
    fn the_probe_is_disabled_by_default_and_spawns_nothing() {
        let spawned = Cell::new(0);
        let spawn = |_: &ClaudeProbeLaunch| -> std::io::Result<Box<dyn ProbePty>> {
            spawned.set(spawned.get() + 1);
            Ok(Box::new(FakePty::default()))
        };
        let home = tempfile::tempdir().unwrap();
        let snapshot = probe_with(
            &claude_profile(false),
            home.path(),
            1,
            &ProbeGate::new(),
            CLAUDE_PROBE_TIMEOUT,
            &spawn,
        );
        assert_eq!(snapshot.status, QuotaStatus::ProbeDisabled);
        assert_eq!(snapshot.five_hour_remaining_pct, None, "disabled is not 0%");
        assert_eq!(spawned.get(), 0);
        assert!(
            !home.path().join(SETTINGS_FILE).exists(),
            "nothing is written either"
        );
    }

    #[test]
    fn a_trust_or_auth_prompt_kills_the_probe_without_answering() {
        for prompt in [
            "\x1b[2J Do you trust the files in this folder?\r\n \u{276f} 1. Yes, proceed\r\n",
            "Select login method:\r\n 1. Claude account with subscription",
            "Invalid API key \u{00b7} Please run /login",
        ] {
            let mut pty = FakePty::with(vec![
                output("Welcome to Claude Code\r\n"),
                output(prompt),
                output(USAGE_SCREEN),
            ]);
            let outcome = drive_usage_probe(
                &mut pty,
                Instant::now() + CLAUDE_PROBE_TIMEOUT,
                IDLE_WAIT,
                1,
            );
            assert_eq!(
                outcome,
                Err(QuotaStatus::ProbeBlocked {
                    reason: INTERACTIVE_PROMPT_REQUIRED.into()
                }),
                "{prompt:?}"
            );
            assert!(pty.killed, "{prompt:?}");
            assert!(
                pty.sent.is_empty(),
                "nothing is typed into a prompt: {prompt:?}"
            );
            assert_eq!(
                pty.script.len(),
                1,
                "the probe stops reading at the prompt: {prompt:?}"
            );
        }
    }

    #[test]
    fn an_opted_in_probe_records_a_blocked_prompt() {
        let killed = std::rc::Rc::new(Cell::new(false));
        struct Watched(FakePty, std::rc::Rc<Cell<bool>>);
        impl ProbePty for Watched {
            fn send(&mut self, bytes: &[u8]) -> std::io::Result<()> {
                self.0.send(bytes)
            }
            fn recv(&mut self, wait: Duration) -> PtyRecv {
                self.0.recv(wait)
            }
            fn kill(&mut self) {
                self.1.set(true);
            }
        }
        let flag = std::rc::Rc::clone(&killed);
        let spawn = move |launch: &ClaudeProbeLaunch| -> std::io::Result<Box<dyn ProbePty>> {
            assert!(launch.home.file_name().is_some());
            Ok(Box::new(Watched(
                FakePty::with(vec![output("Do you trust the files in this folder?")]),
                std::rc::Rc::clone(&flag),
            )))
        };
        let home = tempfile::tempdir().unwrap();
        let snapshot = probe_with(
            &claude_profile(true),
            home.path(),
            1,
            &ProbeGate::new(),
            CLAUDE_PROBE_TIMEOUT,
            &spawn,
        );
        assert_eq!(
            snapshot.status,
            QuotaStatus::ProbeBlocked {
                reason: INTERACTIVE_PROMPT_REQUIRED.into()
            }
        );
        assert!(killed.get());
        assert!(
            !home.path().join(SETTINGS_FILE).exists(),
            "the temporary settings are removed"
        );
    }

    #[test]
    fn usage_is_typed_once_the_session_is_quiet_and_its_screen_parses() {
        let mut pty = FakePty::with(vec![
            output("\x1b[?25l> Try \"fix lint errors\"\r\n"),
            PtyRecv::Idle,
            output(USAGE_SCREEN),
        ]);
        let snapshot = drive_usage_probe(
            &mut pty,
            Instant::now() + CLAUDE_PROBE_TIMEOUT,
            IDLE_WAIT,
            9,
        )
        .unwrap();
        assert_eq!(pty.sent, vec![USAGE_COMMAND.to_vec()]);
        assert_eq!(snapshot.five_hour_remaining_pct, Some(86.0));
        assert_eq!(snapshot.weekly_remaining_pct, Some(60.0));
        assert_eq!(snapshot.status, QuotaStatus::Fresh);
    }

    #[test]
    fn a_probe_past_its_deadline_or_exited_is_a_typed_error() {
        let mut pty = FakePty::with(vec![output("starting")]);
        assert_eq!(
            drive_usage_probe(&mut pty, Instant::now(), IDLE_WAIT, 1),
            Err(QuotaStatus::ProbeError {
                code: "PROBE_TIMEOUT".into()
            })
        );
        assert!(pty.killed);
        let mut closed = FakePty::with(vec![]);
        assert_eq!(
            drive_usage_probe(
                &mut closed,
                Instant::now() + CLAUDE_PROBE_TIMEOUT,
                IDLE_WAIT,
                1
            ),
            Err(QuotaStatus::ProbeError {
                code: "CLAUDE_EXITED".into()
            })
        );
    }

    #[test]
    fn resolve_windows_claude_prefers_exe_and_wraps_cmd_shims() {
        let dir1 = tempfile::tempdir().unwrap();
        let dir2 = tempfile::tempdir().unwrap();
        let cmd_shim = dir1.path().join("claude.cmd");
        std::fs::write(&cmd_shim, "@echo off\r\n").unwrap();
        let later_exe = dir2.path().join("claude.exe");
        std::fs::write(&later_exe, b"MZ").unwrap();
        let path_var = std::env::join_paths([dir1.path(), dir2.path()]).unwrap();
        let args = vec![
            OsString::from("--settings"),
            OsString::from("a & b's probe.json"),
        ];

        // Earlier PATH dir's `.cmd` wins over a later PATH dir's `.exe`.
        let (prog, resolved_args) =
            resolve_windows_claude_in_paths(&OsString::from("claude.exe"), &args, Some(&path_var))
                .expect("should resolve claude.cmd shim");
        assert!(
            prog.to_string_lossy()
                .to_ascii_lowercase()
                .ends_with("powershell.exe"),
            "unexpected wrapper program: {prog:?}"
        );
        assert_eq!(resolved_args[0], OsString::from("-NoProfile"));
        assert_eq!(resolved_args[1], OsString::from("-NonInteractive"));
        assert_eq!(resolved_args[2], OsString::from("-EncodedCommand"));
        let expected_script = format!(
            "& '{}' '--settings' 'a & b''s probe.json'",
            cmd_shim.to_string_lossy().replace('\'', "''")
        );
        assert_eq!(
            resolved_args[3],
            OsString::from(ferryx_foundation::util::powershell_encoded_command(
                &expected_script
            ))
        );

        // Within the same PATH dir, `.exe` takes precedence over `.cmd`.
        let exe = dir1.path().join("claude.exe");
        std::fs::write(&exe, b"MZ").unwrap();
        let (prog, resolved_args) =
            resolve_windows_claude_in_paths(&OsString::from("claude.exe"), &args, Some(&path_var))
                .expect("should prefer claude.exe over claude.cmd in same dir");
        assert_eq!(prog, exe.into_os_string());
        assert_eq!(resolved_args, args);
    }

    #[test]
    fn a_missing_claude_binary_is_typed() {
        let spawn = |_: &ClaudeProbeLaunch| -> std::io::Result<Box<dyn ProbePty>> {
            Err(std::io::ErrorKind::NotFound.into())
        };
        let home = tempfile::tempdir().unwrap();
        let snapshot = probe_with(
            &claude_profile(true),
            home.path(),
            1,
            &ProbeGate::new(),
            CLAUDE_PROBE_TIMEOUT,
            &spawn,
        );
        assert_eq!(
            snapshot.status,
            QuotaStatus::ProbeError {
                code: "CLAUDE_NOT_FOUND".into()
            }
        );
    }

    #[test]
    fn the_usage_screen_needs_the_session_line() {
        assert!(parse_usage_screen("Current week (all models)\n 3% used", 1).is_none());
        let snapshot = parse_usage_screen("Current session\n 100% used\n", 1).unwrap();
        assert_eq!(snapshot.five_hour_remaining_pct, Some(0.0));
        assert_eq!(
            snapshot.weekly_remaining_pct, None,
            "an absent week line is unknown, not 0%"
        );
    }

    #[test]
    fn the_passive_status_line_parser_reads_rate_limits() {
        let input = serde_json::json!({
            "model": { "id": "claude-opus" },
            "rate_limits": {
                "five_hour": { "used_percentage": 30.0, "resets_at": 1765000000 },
                "seven_day": { "used_percentage": 75.0, "resets_at": 1765400000 }
            }
        });
        let snapshot = parse_status_line(&input, 3).unwrap();
        assert_eq!(snapshot.five_hour_remaining_pct, Some(70.0));
        assert_eq!(snapshot.weekly_remaining_pct, Some(25.0));
        assert_eq!(snapshot.weekly_resets_at_ms, Some(1_765_400_000_000));
        assert!(parse_status_line(&serde_json::json!({ "model": {} }), 3).is_none());
        assert!(parse_status_line(&serde_json::json!({ "rate_limits": {} }), 3).is_none());
    }

    #[test]
    fn passive_readings_are_stored_while_the_hidden_probe_is_off() {
        let dir = tempfile::tempdir().unwrap();
        let store = AgentAccountStore::new(dir.path());
        store
            .upsert(
                super::super::UpsertAccountRequest {
                    id: "c1".into(),
                    provider: AccountProvider::Claude,
                    label: None,
                    enabled: None,
                    claude_usage_probe_opt_in: None,
                },
                1,
            )
            .unwrap();
        let input =
            serde_json::json!({ "rate_limits": { "five_hour": { "used_percentage": 10 } } });
        let stored = ingest_status_line(&store, "c1", &input, 5)
            .unwrap()
            .unwrap();
        assert_eq!(store.profile("c1").unwrap().last_quota, Some(stored));
        // The opt-out probe reports disabled but keeps the passive reading.
        let probed = super::super::probe_profile_blocking(&store, "c1", 6).unwrap();
        assert_eq!(probed.five_hour_remaining_pct, Some(90.0));
        assert_eq!(probed.status, QuotaStatus::Fresh);
    }
}
