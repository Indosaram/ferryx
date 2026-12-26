//! Codex quota probe: `codex app-server` over stdio, JSON-RPC `account/rateLimits/read`.
//!
//! Bounded on every axis: at most one probe per profile at a time and per
//! [`CODEX_PROBE_CADENCE_MS`], a [`CODEX_PROBE_TIMEOUT`] deadline after which the child is
//! killed, and a missing binary reported as `ProbeError { code: "CODEX_NOT_FOUND" }`. Blocking;
//! callers go through `ferryx_foundation::blocking::run_blocking`.
use std::ffi::OsString;
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::sync::LazyLock;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use super::{AccountProvider, AgentAccountProfile, ProbeGate, QuotaSnapshot, QuotaStatus};

pub const CODEX_PROBE_CADENCE_MS: u64 = 300_000;
pub const CODEX_PROBE_TIMEOUT: Duration = Duration::from_secs(10);
pub const RATE_LIMITS_METHOD: &str = "account/rateLimits/read";
/// `codex app-server` speaks JSON-RPC over stdio by default.
const APP_SERVER_ARGS: &[&str] = &["app-server"];
const INITIALIZE_ID: u64 = 1;
const RATE_LIMITS_ID: u64 = 2;
/// Windows installs codex as an npm `.cmd` shim as often as a native `.exe`.
#[cfg(windows)]
const DEFAULT_PROGRAMS: &[&str] = &["codex.exe", "codex.cmd"];
#[cfg(not(windows))]
const DEFAULT_PROGRAMS: &[&str] = &["codex"];

static GATE: LazyLock<ProbeGate> = LazyLock::new(ProbeGate::new);

#[derive(Debug, Clone)]
pub struct CodexProbeConfig {
    /// `None` tries the platform's default program names on `PATH`.
    pub program: Option<OsString>,
    pub timeout: Duration,
}

impl Default for CodexProbeConfig {
    fn default() -> Self {
        Self {
            program: None,
            timeout: CODEX_PROBE_TIMEOUT,
        }
    }
}

/// Probes `profile` with its managed `home` as `CODEX_HOME`.
pub fn probe(profile: &AgentAccountProfile, home: &Path, now_ms: u64) -> QuotaSnapshot {
    probe_with(profile, home, now_ms, &GATE, &CodexProbeConfig::default())
}

pub fn probe_with(
    profile: &AgentAccountProfile,
    home: &Path,
    now_ms: u64,
    gate: &ProbeGate,
    config: &CodexProbeConfig,
) -> QuotaSnapshot {
    let previous = profile.last_quota.as_ref();
    if profile.provider != AccountProvider::Codex {
        return QuotaSnapshot::carrying(
            previous,
            QuotaStatus::ProbeError {
                code: "PROVIDER_MISMATCH".into(),
            },
            now_ms,
        );
    }
    if !profile.enabled {
        return QuotaSnapshot::carrying(previous, QuotaStatus::ProbeDisabled, now_ms);
    }
    let Ok(_ticket) = gate.try_begin(&profile.id, now_ms, CODEX_PROBE_CADENCE_MS) else {
        return previous.map_or_else(
            || QuotaSnapshot::unknown(now_ms),
            |snapshot| snapshot.effective(now_ms, CODEX_PROBE_CADENCE_MS),
        );
    };
    match run_exchange(home, config, now_ms) {
        Ok(snapshot) => snapshot,
        Err(code) => QuotaSnapshot::carrying(
            previous,
            QuotaStatus::ProbeError { code: code.into() },
            now_ms,
        ),
    }
}

fn spawn_app_server(
    home: &Path,
    config: &CodexProbeConfig,
) -> Result<std::process::Child, &'static str> {
    let programs: Vec<OsString> = match &config.program {
        Some(program) => vec![program.clone()],
        None => DEFAULT_PROGRAMS.iter().map(OsString::from).collect(),
    };
    for program in programs {
        let mut command = Command::new(&program);
        command
            .args(APP_SERVER_ARGS)
            .env("CODEX_HOME", home)
            .current_dir(home)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt as _;
            command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        }
        match command.spawn() {
            Ok(child) => return Ok(child),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => return Err("CODEX_SPAWN_FAILED"),
        }
    }
    Err("CODEX_NOT_FOUND")
}

fn requests() -> String {
    let lines = [
        json!({
            "method": "initialize",
            "id": INITIALIZE_ID,
            "params": { "clientInfo": { "name": "ferryx", "title": "Ferryx", "version": env!("CARGO_PKG_VERSION") } },
        }),
        json!({ "method": "initialized" }),
        json!({ "method": RATE_LIMITS_METHOD, "id": RATE_LIMITS_ID }),
    ];
    lines.iter().map(|line| format!("{line}\n")).collect()
}

fn run_exchange(
    home: &Path,
    config: &CodexProbeConfig,
    now_ms: u64,
) -> Result<QuotaSnapshot, &'static str> {
    let mut child = spawn_app_server(home, config)?;
    let deadline = Instant::now() + config.timeout;
    let (Some(mut stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
        let _ = child.kill();
        let _ = child.wait();
        return Err("CODEX_SPAWN_FAILED");
    };
    let (sender, receiver) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines() {
            let Ok(line) = line else { break };
            if sender.send(line).is_err() {
                break;
            }
        }
    });
    let result = match stdin
        .write_all(requests().as_bytes())
        .and_then(|()| stdin.flush())
    {
        Ok(()) => await_rate_limits(&receiver, deadline, now_ms),
        Err(_) => Err("CODEX_EXITED"),
    };
    // The answer (or the deadline) ends the server; stdout closing then ends the reader thread.
    let _ = child.kill();
    let _ = child.wait();
    drop(stdin);
    result
}

/// Waits for the rate-limit answer among the server's lines until `deadline`.
pub(crate) fn await_rate_limits(
    lines: &Receiver<String>,
    deadline: Instant,
    now_ms: u64,
) -> Result<QuotaSnapshot, &'static str> {
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err("PROBE_TIMEOUT");
        }
        match lines.recv_timeout(remaining) {
            Ok(line) => {
                if let Some(answer) = parse_rate_limits_line(&line, now_ms) {
                    return answer;
                }
            }
            Err(RecvTimeoutError::Timeout) => return Err("PROBE_TIMEOUT"),
            Err(RecvTimeoutError::Disconnected) => return Err("CODEX_EXITED"),
        }
    }
}

/// The rate-limit answer in one server line, or `None` for any other line (the initialize
/// answer, notifications, noise).
pub fn parse_rate_limits_line(
    line: &str,
    now_ms: u64,
) -> Option<Result<QuotaSnapshot, &'static str>> {
    let message: Value = serde_json::from_str(line.trim()).ok()?;
    if message.get("id").and_then(Value::as_u64) != Some(RATE_LIMITS_ID) {
        return None;
    }
    if message.get("error").is_some() {
        return Some(Err("CODEX_RPC_ERROR"));
    }
    Some(
        message
            .get("result")
            .map_or(Err("CODEX_RATE_LIMITS_MALFORMED"), |result| {
                parse_rate_limits_result(result, now_ms)
            }),
    )
}

struct Window {
    remaining_pct: f64,
    minutes: Option<i64>,
    resets_at_ms: Option<u64>,
}

fn field<'a>(value: &'a Value, names: &[&str]) -> Option<&'a Value> {
    names
        .iter()
        .find_map(|name| value.get(*name))
        .filter(|value| !value.is_null())
}

/// Epoch seconds or milliseconds to milliseconds.
pub(crate) fn epoch_ms(value: &Value) -> Option<u64> {
    let raw = value.as_u64().or_else(|| {
        value
            .as_f64()
            .filter(|v| v.is_finite() && *v >= 0.0)
            .map(|v| v as u64)
    })?;
    Some(if raw < 1_000_000_000_000 {
        raw.saturating_mul(1000)
    } else {
        raw
    })
}

fn window(value: Option<&Value>) -> Option<Window> {
    let value = value?;
    let used = field(value, &["usedPercent", "used_percent"])?
        .as_f64()
        .filter(|used| used.is_finite())?;
    Some(Window {
        remaining_pct: (100.0 - used).clamp(0.0, 100.0),
        minutes: field(
            value,
            &["windowDurationMins", "window_minutes", "windowMinutes"],
        )
        .and_then(Value::as_i64),
        resets_at_ms: field(value, &["resetsAt", "resets_at"]).and_then(epoch_ms),
    })
}

/// A `account/rateLimits/read` result: `{ rateLimits: { primary, secondary } }` (or the snapshot
/// itself). A window of a day or longer is the weekly one; otherwise `primary` is the five-hour
/// window and `secondary` the weekly one.
pub fn parse_rate_limits_result(
    result: &Value,
    now_ms: u64,
) -> Result<QuotaSnapshot, &'static str> {
    let limits = field(result, &["rateLimits", "rate_limits"]).unwrap_or(result);
    let mut five_hour = None;
    let mut weekly = None;
    for (slot, default_weekly) in [
        (window(limits.get("primary")), false),
        (window(limits.get("secondary")), true),
    ] {
        let Some(slot) = slot else { continue };
        let is_weekly = slot
            .minutes
            .map_or(default_weekly, |minutes| minutes >= 24 * 60);
        let target = if is_weekly {
            &mut weekly
        } else {
            &mut five_hour
        };
        if target.is_none() {
            *target = Some(slot);
        }
    }
    if five_hour.is_none() && weekly.is_none() {
        return Err("CODEX_RATE_LIMITS_MALFORMED");
    }
    Ok(QuotaSnapshot {
        five_hour_remaining_pct: five_hour.as_ref().map(|window| window.remaining_pct),
        weekly_remaining_pct: weekly.as_ref().map(|window| window.remaining_pct),
        resets_at_ms: five_hour.as_ref().and_then(|window| window.resets_at_ms),
        weekly_resets_at_ms: weekly.as_ref().and_then(|window| window.resets_at_ms),
        sampled_at_ms: now_ms,
        status: QuotaStatus::Fresh,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn codex_profile() -> AgentAccountProfile {
        AgentAccountProfile {
            id: "x1".into(),
            provider: AccountProvider::Codex,
            label: "x1".into(),
            enabled: true,
            claude_usage_probe_opt_in: false,
            home_dir_name: "x1".into(),
            created_at_ms: 0,
            last_quota: None,
            quota_blocked_until_ms: None,
        }
    }

    #[test]
    fn the_rate_limit_answer_is_parsed_into_headroom() {
        let line = r#"{"id":2,"result":{"rateLimits":{"primary":{"usedPercent":25.5,"windowDurationMins":300,"resetsAt":1765000000},"secondary":{"usedPercent":90,"windowDurationMins":10080,"resetsAt":1765400000}}}}"#;
        let snapshot = parse_rate_limits_line(line, 42).unwrap().unwrap();
        assert_eq!(snapshot.five_hour_remaining_pct, Some(74.5));
        assert_eq!(snapshot.weekly_remaining_pct, Some(10.0));
        assert_eq!(snapshot.resets_at_ms, Some(1_765_000_000_000));
        assert_eq!(snapshot.weekly_resets_at_ms, Some(1_765_400_000_000));
        assert_eq!(snapshot.sampled_at_ms, 42);
        assert_eq!(snapshot.status, QuotaStatus::Fresh);
    }

    #[test]
    fn window_lengths_decide_which_window_is_weekly() {
        let result = json!({ "primary": { "used_percent": 10, "window_minutes": 10080 }, "secondary": null });
        let snapshot = parse_rate_limits_result(&result, 1).unwrap();
        assert_eq!(
            snapshot.five_hour_remaining_pct, None,
            "an unknown window is not 0%"
        );
        assert_eq!(snapshot.weekly_remaining_pct, Some(90.0));
        let over = json!({ "rateLimits": { "primary": { "usedPercent": 140 } } });
        assert_eq!(
            parse_rate_limits_result(&over, 1)
                .unwrap()
                .five_hour_remaining_pct,
            Some(0.0)
        );
    }

    #[test]
    fn other_lines_errors_and_malformed_answers_are_typed() {
        assert!(parse_rate_limits_line(r#"{"id":1,"result":{"userAgent":"codex"}}"#, 1).is_none());
        assert!(parse_rate_limits_line(r#"{"method":"account/updated","params":{}}"#, 1).is_none());
        assert!(parse_rate_limits_line("not json", 1).is_none());
        assert_eq!(
            parse_rate_limits_line(r#"{"id":2,"error":{"code":-32601,"message":"no"}}"#, 1),
            Some(Err("CODEX_RPC_ERROR"))
        );
        assert_eq!(
            parse_rate_limits_line(r#"{"id":2,"result":{"rateLimits":{}}}"#, 1),
            Some(Err("CODEX_RATE_LIMITS_MALFORMED"))
        );
    }

    #[test]
    fn the_answer_is_awaited_past_other_lines() {
        let (sender, receiver) = std::sync::mpsc::channel();
        sender.send(r#"{"id":1,"result":{}}"#.to_owned()).unwrap();
        sender
            .send(r#"{"id":2,"result":{"rateLimits":{"primary":{"usedPercent":0}}}}"#.to_owned())
            .unwrap();
        let snapshot =
            await_rate_limits(&receiver, Instant::now() + Duration::from_secs(5), 1).unwrap();
        assert_eq!(snapshot.five_hour_remaining_pct, Some(100.0));
    }

    #[test]
    fn a_silent_server_times_out_and_an_exited_one_is_reported() {
        let (sender, receiver) = std::sync::mpsc::channel::<String>();
        assert_eq!(
            await_rate_limits(&receiver, Instant::now(), 1),
            Err("PROBE_TIMEOUT")
        );
        drop(sender);
        assert_eq!(
            await_rate_limits(&receiver, Instant::now() + Duration::from_secs(5), 1),
            Err("CODEX_EXITED")
        );
    }

    #[test]
    fn a_missing_binary_is_codex_not_found() {
        let home = tempfile::tempdir().unwrap();
        let config = CodexProbeConfig {
            program: Some("ferryx-test-codex-binary-that-does-not-exist".into()),
            timeout: CODEX_PROBE_TIMEOUT,
        };
        let snapshot = probe_with(&codex_profile(), home.path(), 5, &ProbeGate::new(), &config);
        assert_eq!(
            snapshot.status,
            QuotaStatus::ProbeError {
                code: "CODEX_NOT_FOUND".into()
            }
        );
        assert_eq!(snapshot.five_hour_remaining_pct, None);
    }

    #[test]
    fn a_probe_inside_the_cadence_reuses_the_last_reading() {
        let home = tempfile::tempdir().unwrap();
        let gate = ProbeGate::new();
        let config = CodexProbeConfig {
            program: Some("ferryx-test-codex-binary-that-does-not-exist".into()),
            timeout: CODEX_PROBE_TIMEOUT,
        };
        probe_with(&codex_profile(), home.path(), 5, &gate, &config);
        let again = probe_with(&codex_profile(), home.path(), 6, &gate, &config);
        assert_eq!(
            again.status,
            QuotaStatus::Unknown,
            "throttled, not re-spawned and not 0%"
        );
        let disabled = AgentAccountProfile {
            enabled: false,
            ..codex_profile()
        };
        assert_eq!(
            probe_with(&disabled, home.path(), 7, &ProbeGate::new(), &config).status,
            QuotaStatus::ProbeDisabled
        );
    }
}
