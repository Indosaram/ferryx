//! Deterministic rate-limit and usage-cap detection for coding agents (Claude Code, Codex,
//! and generic provider 429 / quota exhaustion signals), plus reset-timestamp and cooldown
//! extraction.
//!
//! Pure and deterministic: every relative or wall-clock hint resolves against the caller-supplied
//! `now_ms` without reading a system clock or relying on OS-local timezone tables.

use std::sync::LazyLock;

use regex::Regex;
use serde::{Deserialize, Serialize};

use crate::region::ScreenInput;

/// Provider identified from the limit message or caller hint.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum UsageLimitProvider {
    Claude,
    Codex,
    Unknown,
}

impl UsageLimitProvider {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::Unknown => "unknown",
        }
    }

    /// Infer provider from an agent id, binary name, or pane title hint.
    pub fn from_hint(raw: &str) -> Self {
        let lower = raw.trim().to_ascii_lowercase();
        if lower.contains("claude") || lower.contains("anthropic") {
            Self::Claude
        } else if lower.contains("codex") || lower.contains("openai") || lower.contains("chatgpt") {
            Self::Codex
        } else {
            Self::Unknown
        }
    }
}

/// Granularity of the detected usage or rate limit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum UsageLimitKind {
    /// Rolling 5-hour / session usage cap.
    SessionWindow,
    /// Weekly / 7-day usage cap.
    WeeklyWindow,
    /// Short-window HTTP 429 / per-minute rate limit.
    RateLimit,
    /// Provider usage/quota cap without explicit window granularity.
    UsageCap,
}

/// Parsed reset timestamp and/or relative cooldown from a limit message.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ParsedResetHint {
    /// Absolute reset timestamp in Unix epoch milliseconds, if deterministically derivable.
    pub expected_reset_at_ms: Option<u64>,
    /// Relative cooldown duration in milliseconds, if explicitly stated.
    pub cooldown_ms: Option<u64>,
}

/// Structured output of a detected usage-limit or rate-limit hit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageLimitDetection {
    pub provider: UsageLimitProvider,
    pub kind: UsageLimitKind,
    /// Stable identifier of the rule that matched.
    pub pattern_id: String,
    /// Absolute reset time (Unix epoch ms) when deterministically parsed.
    pub expected_reset_at_ms: Option<u64>,
    /// Relative cooldown (ms) when deterministically parsed.
    pub cooldown_ms: Option<u64>,
    /// Single-line, ANSI-stripped, bounded excerpt of the matched text.
    pub matched_excerpt: String,
}

const MAX_EXCERPT_CHARS: usize = 160;
const MIN_REASONABLE_EPOCH_SECS: u64 = 1_577_836_800; // 2020-01-01T00:00:00Z
const MIN_REASONABLE_EPOCH_MS: u64 = MIN_REASONABLE_EPOCH_SECS * 1_000;
const MAX_REASONABLE_COOLDOWN_SECS: u64 = 30 * 24 * 60 * 60; // 30 days
const MS_PER_SEC: u64 = 1_000;
const MS_PER_MIN: u64 = 60 * MS_PER_SEC;
const MS_PER_HOUR: u64 = 60 * MS_PER_MIN;
const MS_PER_DAY: u64 = 24 * MS_PER_HOUR;

static ANSI_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\x1b\[[0-9;?<=>]*[ -/]*[@-~]|\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)|\x1b[@-Z\\-_]")
        .expect("valid ANSI regex")
});

/// Strips terminal ANSI escape sequences from `raw`.
pub fn strip_ansi(raw: &str) -> String {
    ANSI_RE.replace_all(raw, "").into_owned()
}

// --- Pattern regexes ---

static CLAUDE_HIT_LIMIT_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\byou(?:'ve| have)\s+hit\s+your\s+(?:claude\s+)?(?:5-?hour\s+|five-?hour\s+|weekly\s+|session\s+)?limit\b")
        .expect("valid regex")
});

static CLAUDE_USAGE_LIMIT_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)\b(?:claude(?:\s+ai|\s+code)?\s+(?:usage|session|weekly|5-?hour)\s+limit\s+(?:reached|exceeded|hit|exhausted)|your\s+(?:5-?hour|five-?hour|weekly|session|claude)\s+(?:usage\s+)?limit\s+(?:has\s+been\s+)?(?:reached|exceeded|hit|exhausted)|(?:5-?hour|five-?hour|weekly)\s+usage\s+limit\s+(?:reached|exceeded|hit|exhausted))",
    )
    .expect("valid regex")
});

static CLAUDE_RATE_LIMIT_JSON_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?i)["']type["']\s*:\s*["']rate_limit_error["']|\brate_limit_error\b"#)
        .expect("valid regex")
});

static CODEX_USAGE_LIMIT_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?i)\byou(?:'ve| have)\s+(?:hit|reached|exceeded)\s+your\s+(?:codex\s+)?usage\s+limit\b|\bcodex\s+usage\s+limit\s+(?:reached|exceeded|hit)\b|["'](?:code|type)["']\s*:\s*["']usage_limit_(?:reached|exceeded)["']|\busage_limit_(?:reached|exceeded)\b"#,
    )
    .expect("valid regex")
});

static GENERIC_USAGE_LIMIT_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)\b(?:usage\s+limit\s+(?:reached|exceeded|hit|exhausted)|hit\s+your\s+usage\s+limit|exceeded\s+your\s+(?:current\s+)?(?:(?:weekly|monthly|session|5-?hour|five-?hour)(?:\s+usage)?|usage)\s+(?:limit|quota)|quota\s+(?:exceeded|exhausted)|resource_exhausted)\b",
    )
    .expect("valid regex")
});

static RATE_LIMIT_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?i)(?:\brate\s+limit\s+(?:reached|exceeded|hit)\b|\bhit\s+(?:your|the|a)\s+rate\s+limit\b|\brate_limit_exceeded\b|["'](?:code|type)["']\s*:\s*["']rate_limit_exceeded["']|\btoo\s+many\s+requests\b|\b(?:http|status|api\s+error:?|error)\s*429\b)"#,
    )
    .expect("valid regex")
});

static OVERAGE_BILLING_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)\b(?:overage\s+billing|billing_overage|provider_overage|enable\s+overage|pay\s+as\s+you\s+go)\b",
    )
    .expect("valid regex")
});

// --- Timestamp / cooldown parser regexes ---

static EPOCH_FIELD_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?i)(?:["']?(?:resets?_?at|reset_?at_?ms|resets?AtMs|resets?At)["']?\s*[:=]\s*|\bresets?\s+at\s+)(\d{10,13})\b"#,
    )
    .expect("valid regex")
});

static COOLDOWN_MS_FIELD_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?i)["']?(?:retry_?after_?ms|retryAfterMs|resets?_?in_?ms|resetsInMs)["']?\s*[:=]\s*(\d{1,12})\b"#,
    )
    .expect("valid regex")
});

static COOLDOWN_SECS_FIELD_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?i)(?:["']?(?:resets?_?in_?seconds|resetsInSeconds|retry_?after_?seconds|retryAfterSeconds)["']?\s*[:=]\s*|\bretry[-_]after\s*[:=]\s*)(\d{1,9})\b"#,
    )
    .expect("valid regex")
});

static ISO_TIMESTAMP_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"\b(\d{4})-(\d{2})-(\d{2})[T ](\d{2}):(\d{2})(?::(\d{2}))?(?:\.(\d{1,9}))?(Z|z|[+-]\d{2}:?\d{2})\b",
    )
    .expect("valid regex")
});

static RELATIVE_DURATION_CTX_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)\b(?:in|after|wait(?:\s+for)?)\s+(?:about\s+|approximately\s+)?((?:\d+\s*(?:days?|d|hours?|hrs?|hr|h|minutes?|mins?|min|m|seconds?|secs?|sec|s)(?:[\s,]+(?:and\s+)?)?)+)",
    )
    .expect("valid regex")
});

static DURATION_PART_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)(\d+)\s*(days?|d|hours?|hrs?|hr|h|minutes?|mins?|min|m|seconds?|secs?|sec|s)\b",
    )
    .expect("valid regex")
});

static MONTH_DAY_TIME_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)\b(jan(?:uary)?|feb(?:ruary)?|mar(?:ch)?|apr(?:il)?|may|jun(?:e)?|jul(?:y)?|aug(?:ust)?|sep(?:t(?:ember)?)?|oct(?:ober)?|nov(?:ember)?|dec(?:ember)?)\s+(\d{1,2})(?:st|nd|rd|th)?(?:,?\s+(\d{4}))?(?:\s*,?\s*(?:at\s+)?)(\d{1,2})(?::(\d{2}))?\s*(am|pm)?\s*\(?\s*(etc/utc|utc(?:[+-]\d{1,2}(?::\d{2})?)?|gmt(?:[+-]\d{1,2}(?::\d{2})?)?|est|edt|cst|cdt|mst|mdt|pst|pdt|kst|jst|cet|cest|z)\s*\)?",
    )
    .expect("valid regex")
});

static WALL_TIME_TZ_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)\b(?:resets?(?:\s+at)?|try\s+again\s+at|available\s+at|until)\s+(\d{1,2})(?::(\d{2}))?\s*(am|pm)?\s*\(?\s*(etc/utc|utc(?:[+-]\d{1,2}(?::\d{2})?)?|gmt(?:[+-]\d{1,2}(?::\d{2})?)?|est|edt|cst|cdt|mst|mdt|pst|pdt|kst|jst|cet|cest)\s*\)?",
    )
    .expect("valid regex")
});

fn is_source_or_diff_line(trimmed: &str) -> bool {
    if trimmed.is_empty() {
        return true;
    }
    const CODE_PREFIXES: &[&str] = &[
        "fn ",
        "pub fn ",
        "pub(crate) fn ",
        "async fn ",
        "pub async fn ",
        "let ",
        "const ",
        "static ",
        "struct ",
        "pub struct ",
        "enum ",
        "pub enum ",
        "impl ",
        "use ",
        "mod ",
        "//",
        "/*",
        "diff --git ",
        "+++ ",
        "--- ",
        "@@ ",
        "import ",
        "export ",
        "function ",
        "class ",
        "def ",
    ];
    CODE_PREFIXES
        .iter()
        .any(|prefix| trimmed.starts_with(prefix))
}

fn looks_like_code_assignment(trimmed: &str) -> bool {
    let lower = trimmed.to_ascii_lowercase();
    (lower.contains("rate_limit") || lower.contains("usage_limit") || lower.contains("quota"))
        && (trimmed.contains(" = ") || trimmed.contains("::") || trimmed.ends_with(';'))
        && !lower.contains("reached")
        && !lower.contains("exceeded")
        && !lower.contains("exhausted")
        && !lower.contains("hit your")
        && !lower.contains("too many requests")
        && !lower.contains("429")
}

/// Howard Hinnant's civil-from-days / days-from-civil algorithm (days since 1970-01-01).
fn days_from_civil(year: i64, month: u32, day: u32) -> Option<i64> {
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    let max_day = days_in_month(year, month);
    if day > max_day {
        return None;
    }
    let y = year - i64::from(month <= 2);
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as u64;
    let m = u64::from(month);
    let d = u64::from(day);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    Some(era * 146_097 + doe as i64 - 719_468)
}

fn civil_from_days(days_since_epoch: i64) -> (i64, u32, u32) {
    let z = days_since_epoch + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let year = y + i64::from(m <= 2);
    (year, m, d)
}

fn is_leap_year(year: i64) -> bool {
    (year % 4 == 0 && year % 100 != 0) || (year % 400 == 0)
}

fn days_in_month(year: i64, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if is_leap_year(year) => 29,
        2 => 28,
        _ => 0,
    }
}

fn parse_month_name(name: &str) -> Option<u32> {
    let lower = name.to_ascii_lowercase();
    let prefix = lower.get(..3)?;
    match prefix {
        "jan" => Some(1),
        "feb" => Some(2),
        "mar" => Some(3),
        "apr" => Some(4),
        "may" => Some(5),
        "jun" => Some(6),
        "jul" => Some(7),
        "aug" => Some(8),
        "sep" => Some(9),
        "oct" => Some(10),
        "nov" => Some(11),
        "dec" => Some(12),
        _ => None,
    }
}

/// Parse a deterministic timezone label into its offset from UTC in seconds.
/// Returns `None` for ambiguous or DST-dependent IANA zones (e.g. `America/New_York`).
fn parse_tz_offset_secs(raw: &str) -> Option<i64> {
    let norm = raw.trim().to_ascii_lowercase();
    match norm.as_str() {
        "z" | "utc" | "gmt" | "etc/utc" => return Some(0),
        "est" | "cdt" => return Some(-5 * 3600),
        "edt" => return Some(-4 * 3600),
        "cst" | "mdt" => return Some(-6 * 3600),
        "mst" | "pdt" => return Some(-7 * 3600),
        "pst" => return Some(-8 * 3600),
        "cet" => return Some(3600),
        "cest" => return Some(2 * 3600),
        "kst" | "jst" => return Some(9 * 3600),
        _ => {}
    }
    let rest = norm
        .strip_prefix("utc")
        .or_else(|| norm.strip_prefix("gmt"))
        .unwrap_or(&norm);
    let (sign, digits) = if let Some(d) = rest.strip_prefix('+') {
        (1i64, d)
    } else if let Some(d) = rest.strip_prefix('-') {
        (-1i64, d)
    } else {
        return None;
    };
    let (hours_str, mins_str) = match digits.split_once(':') {
        Some((h, m)) => (h, m),
        None if digits.is_ascii() && digits.len() == 4 => (&digits[..2], &digits[2..]),
        None => (digits, "0"),
    };
    let hours: i64 = hours_str.parse().ok()?;
    let mins: i64 = mins_str.parse().ok()?;
    if hours > 14 || mins >= 60 {
        return None;
    }
    Some(sign * (hours * 3600 + mins * 60))
}

fn to_24h(hour: u32, ampm: Option<&str>) -> Option<u32> {
    match ampm.map(|s| s.to_ascii_lowercase()).as_deref() {
        Some("am") => {
            if !(1..=12).contains(&hour) {
                return None;
            }
            Some(if hour == 12 { 0 } else { hour })
        }
        Some("pm") => {
            if !(1..=12).contains(&hour) {
                return None;
            }
            Some(if hour == 12 { 12 } else { hour + 12 })
        }
        None => (hour <= 23).then_some(hour),
        _ => None,
    }
}

fn epoch_ms_from_utc_parts(
    year: i64,
    month: u32,
    day: u32,
    hour: u32,
    minute: u32,
    second: u32,
    millis: u32,
    offset_secs: i64,
) -> Option<u64> {
    if hour > 23 || minute > 59 || second > 59 || millis > 999 {
        return None;
    }
    let days = days_from_civil(year, month, day)?;
    let local_secs = days
        .checked_mul(86_400)?
        .checked_add(i64::from(hour) * 3600 + i64::from(minute) * 60 + i64::from(second))?;
    let utc_secs = local_secs.checked_sub(offset_secs)?;
    if utc_secs < 0 {
        return None;
    }
    let ms = (utc_secs as u64)
        .checked_mul(1_000)?
        .checked_add(u64::from(millis))?;
    Some(ms)
}

fn parse_iso8601_ms(text: &str) -> Option<u64> {
    let caps = ISO_TIMESTAMP_RE.captures(text)?;
    let year: i64 = caps.get(1)?.as_str().parse().ok()?;
    let month: u32 = caps.get(2)?.as_str().parse().ok()?;
    let day: u32 = caps.get(3)?.as_str().parse().ok()?;
    let hour: u32 = caps.get(4)?.as_str().parse().ok()?;
    let minute: u32 = caps.get(5)?.as_str().parse().ok()?;
    let second: u32 = caps.get(6).map_or(Ok(0), |m| m.as_str().parse()).ok()?;
    let millis: u32 = match caps.get(7) {
        Some(frac) => {
            let s = frac.as_str();
            let padded = format!("{s:0<3}");
            padded[..3].parse().ok()?
        }
        None => 0,
    };
    let offset_secs = parse_tz_offset_secs(caps.get(8)?.as_str())?;
    epoch_ms_from_utc_parts(year, month, day, hour, minute, second, millis, offset_secs)
}

fn parse_epoch_field_ms(text: &str) -> Option<u64> {
    let caps = EPOCH_FIELD_RE.captures(text)?;
    let raw: u64 = caps.get(1)?.as_str().parse().ok()?;
    if raw >= MIN_REASONABLE_EPOCH_MS {
        Some(raw)
    } else if raw >= MIN_REASONABLE_EPOCH_SECS && raw < 1_000_000_000_000 {
        raw.checked_mul(1_000)
    } else {
        None
    }
}

fn parse_structured_cooldown_ms(text: &str) -> Option<u64> {
    if let Some(caps) = COOLDOWN_MS_FIELD_RE.captures(text) {
        let ms: u64 = caps.get(1)?.as_str().parse().ok()?;
        if ms > 0 && ms <= MAX_REASONABLE_COOLDOWN_SECS * MS_PER_SEC {
            return Some(ms);
        }
    }
    if let Some(caps) = COOLDOWN_SECS_FIELD_RE.captures(text) {
        let secs: u64 = caps.get(1)?.as_str().parse().ok()?;
        if secs > 0 && secs <= MAX_REASONABLE_COOLDOWN_SECS {
            return secs.checked_mul(MS_PER_SEC);
        }
    }
    None
}

fn parse_relative_duration_ms(text: &str) -> Option<u64> {
    for caps in RELATIVE_DURATION_CTX_RE.captures_iter(text) {
        let span = caps.get(1)?.as_str();
        let mut total_ms: u64 = 0;
        let mut matched_any = false;
        for part in DURATION_PART_RE.captures_iter(span) {
            let value: u64 = part.get(1)?.as_str().parse().ok()?;
            let unit = part.get(2)?.as_str().to_ascii_lowercase();
            let factor = match unit.as_str() {
                "d" | "day" | "days" => MS_PER_DAY,
                "h" | "hr" | "hrs" | "hour" | "hours" => MS_PER_HOUR,
                "m" | "min" | "mins" | "minute" | "minutes" => MS_PER_MIN,
                "s" | "sec" | "secs" | "second" | "seconds" => MS_PER_SEC,
                _ => continue,
            };
            total_ms = total_ms.saturating_add(value.saturating_mul(factor));
            matched_any = true;
        }
        if matched_any && total_ms > 0 && total_ms <= MAX_REASONABLE_COOLDOWN_SECS * MS_PER_SEC {
            return Some(total_ms);
        }
    }
    None
}

fn parse_month_day_time_ms(text: &str, now_ms: u64) -> Option<u64> {
    let caps = MONTH_DAY_TIME_RE.captures(text)?;
    let month = parse_month_name(caps.get(1)?.as_str())?;
    let day: u32 = caps.get(2)?.as_str().parse().ok()?;
    let explicit_year: Option<i64> = caps.get(3).and_then(|m| m.as_str().parse::<i64>().ok());
    let raw_hour: u32 = caps.get(4)?.as_str().parse().ok()?;
    let minute: u32 = caps.get(5).map_or(Ok(0), |m| m.as_str().parse()).ok()?;
    let ampm = caps.get(6).map(|m| m.as_str());
    let hour = to_24h(raw_hour, ampm)?;
    let offset_secs = parse_tz_offset_secs(caps.get(7)?.as_str())?;

    if let Some(year) = explicit_year {
        return epoch_ms_from_utc_parts(year, month, day, hour, minute, 0, 0, offset_secs);
    }

    let now_local_secs = i64::try_from(now_ms / 1_000)
        .ok()?
        .checked_add(offset_secs)?;
    let now_days = now_local_secs.div_euclid(86_400);
    let (now_year, _, _) = civil_from_days(now_days);
    let this_year = epoch_ms_from_utc_parts(now_year, month, day, hour, minute, 0, 0, offset_secs);
    match this_year {
        Some(ts) if ts > now_ms => Some(ts),
        _ => epoch_ms_from_utc_parts(now_year + 1, month, day, hour, minute, 0, 0, offset_secs),
    }
}

fn parse_wall_time_tz_ms(text: &str, now_ms: u64) -> Option<u64> {
    let caps = WALL_TIME_TZ_RE.captures(text)?;
    let raw_hour: u32 = caps.get(1)?.as_str().parse().ok()?;
    let minute: u32 = caps.get(2).map_or(Ok(0), |m| m.as_str().parse()).ok()?;
    let ampm = caps.get(3).map(|m| m.as_str());
    let hour = to_24h(raw_hour, ampm)?;
    let offset_secs = parse_tz_offset_secs(caps.get(4)?.as_str())?;

    let now_local_secs = i64::try_from(now_ms / 1_000)
        .ok()?
        .checked_add(offset_secs)?;
    let local_days = now_local_secs.div_euclid(86_400);
    let (year, month, day) = civil_from_days(local_days);
    let candidate = epoch_ms_from_utc_parts(year, month, day, hour, minute, 0, 0, offset_secs)?;
    if candidate > now_ms {
        Some(candidate)
    } else {
        candidate.checked_add(MS_PER_DAY)
    }
}

/// Extracts optional reset timestamp and cooldown duration hints from `text` relative to `now_ms`.
pub fn parse_reset_hint(text: &str, now_ms: u64) -> ParsedResetHint {
    let cleaned = strip_ansi(text);

    if let Some(ts) = parse_epoch_field_ms(&cleaned) {
        let cooldown = ts.checked_sub(now_ms).filter(|&d| d > 0);
        return ParsedResetHint {
            expected_reset_at_ms: Some(ts),
            cooldown_ms: cooldown,
        };
    }

    if let Some(cooldown_ms) = parse_structured_cooldown_ms(&cleaned) {
        return ParsedResetHint {
            expected_reset_at_ms: Some(now_ms.saturating_add(cooldown_ms)),
            cooldown_ms: Some(cooldown_ms),
        };
    }

    if let Some(ts) = parse_iso8601_ms(&cleaned) {
        let cooldown = ts.checked_sub(now_ms).filter(|&d| d > 0);
        return ParsedResetHint {
            expected_reset_at_ms: Some(ts),
            cooldown_ms: cooldown,
        };
    }

    if let Some(cooldown_ms) = parse_relative_duration_ms(&cleaned) {
        return ParsedResetHint {
            expected_reset_at_ms: Some(now_ms.saturating_add(cooldown_ms)),
            cooldown_ms: Some(cooldown_ms),
        };
    }

    if let Some(ts) = parse_month_day_time_ms(&cleaned, now_ms) {
        let cooldown = ts.checked_sub(now_ms).filter(|&d| d > 0);
        return ParsedResetHint {
            expected_reset_at_ms: Some(ts),
            cooldown_ms: cooldown,
        };
    }

    if let Some(ts) = parse_wall_time_tz_ms(&cleaned, now_ms) {
        let cooldown = ts.checked_sub(now_ms).filter(|&d| d > 0);
        return ParsedResetHint {
            expected_reset_at_ms: Some(ts),
            cooldown_ms: cooldown,
        };
    }

    ParsedResetHint::default()
}

fn classify_kind(lower: &str, default_kind: UsageLimitKind) -> UsageLimitKind {
    if lower.contains("weekly") || lower.contains("7-day") || lower.contains("seven-day") {
        UsageLimitKind::WeeklyWindow
    } else if lower.contains("5-hour")
        || lower.contains("5 hour")
        || lower.contains("five-hour")
        || lower.contains("session limit")
    {
        UsageLimitKind::SessionWindow
    } else {
        default_kind
    }
}

fn infer_provider(
    text: &str,
    hint: Option<UsageLimitProvider>,
    pattern_default: UsageLimitProvider,
) -> UsageLimitProvider {
    let from_text = UsageLimitProvider::from_hint(text);
    if from_text != UsageLimitProvider::Unknown {
        return from_text;
    }
    if let Some(hint) = hint.filter(|&p| p != UsageLimitProvider::Unknown) {
        return hint;
    }
    pattern_default
}

fn bounded_excerpt(text: &str) -> String {
    let collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.chars().count() > MAX_EXCERPT_CHARS {
        let mut out: String = collapsed.chars().take(MAX_EXCERPT_CHARS - 3).collect();
        out.push_str("...");
        out
    } else {
        collapsed
    }
}

fn match_candidate(
    window: &str,
    provider_hint: Option<UsageLimitProvider>,
    now_ms: u64,
) -> Option<UsageLimitDetection> {
    if OVERAGE_BILLING_RE.is_match(window) {
        return None;
    }
    let lower = window.to_ascii_lowercase();

    let matched: Option<(&'static str, UsageLimitProvider, UsageLimitKind)> =
        if CLAUDE_HIT_LIMIT_RE.is_match(window) {
            Some((
                "claude_hit_limit",
                infer_provider(window, provider_hint, UsageLimitProvider::Claude),
                classify_kind(&lower, UsageLimitKind::SessionWindow),
            ))
        } else if CLAUDE_USAGE_LIMIT_RE.is_match(window) {
            Some((
                "claude_usage_limit_reached",
                infer_provider(window, provider_hint, UsageLimitProvider::Claude),
                classify_kind(&lower, UsageLimitKind::UsageCap),
            ))
        } else if CLAUDE_RATE_LIMIT_JSON_RE.is_match(window) {
            Some((
                "claude_rate_limit_error",
                infer_provider(window, provider_hint, UsageLimitProvider::Claude),
                classify_kind(&lower, UsageLimitKind::RateLimit),
            ))
        } else if CODEX_USAGE_LIMIT_RE.is_match(window) {
            Some((
                "codex_usage_limit_reached",
                infer_provider(window, provider_hint, UsageLimitProvider::Codex),
                classify_kind(&lower, UsageLimitKind::UsageCap),
            ))
        } else if RATE_LIMIT_RE.is_match(window) {
            Some((
                "provider_rate_limit",
                infer_provider(window, provider_hint, UsageLimitProvider::Unknown),
                classify_kind(&lower, UsageLimitKind::RateLimit),
            ))
        } else if GENERIC_USAGE_LIMIT_RE.is_match(window) {
            Some((
                "provider_usage_cap",
                infer_provider(window, provider_hint, UsageLimitProvider::Unknown),
                classify_kind(&lower, UsageLimitKind::UsageCap),
            ))
        } else {
            None
        };

    let (pattern_id, provider, kind) = matched?;
    let hint = parse_reset_hint(window, now_ms);
    Some(UsageLimitDetection {
        provider,
        kind,
        pattern_id: pattern_id.to_owned(),
        expected_reset_at_ms: hint.expected_reset_at_ms,
        cooldown_ms: hint.cooldown_ms,
        matched_excerpt: bounded_excerpt(window),
    })
}

/// Detects a usage-limit or rate-limit message in `text` (single line or multi-line terminal/error
/// output), skipping source-code/diff lines to avoid false positives.
pub fn detect_usage_limit(
    text: &str,
    provider_hint: Option<UsageLimitProvider>,
    now_ms: u64,
) -> Option<UsageLimitDetection> {
    let stripped = strip_ansi(text);
    let candidate_lines: Vec<&str> = stripped
        .lines()
        .map(str::trim)
        .filter(|line| !is_source_or_diff_line(line) && !looks_like_code_assignment(line))
        .collect();
    if candidate_lines.is_empty() {
        return None;
    }

    // Check from the bottom up so the most recent limit banner on screen wins, joining up to
    // 3 consecutive non-code lines so wrapped reset hints ("You've hit your limit\nResets in 2h")
    // are parsed together.
    for idx in (0..candidate_lines.len()).rev() {
        let line = candidate_lines[idx];
        if let Some(mut detection) = match_candidate(line, provider_hint, now_ms) {
            if detection.expected_reset_at_ms.is_none() {
                let end = (idx + 3).min(candidate_lines.len());
                let joined = candidate_lines[idx..end].join(" ");
                let hint = parse_reset_hint(&joined, now_ms);
                detection.expected_reset_at_ms = hint.expected_reset_at_ms;
                detection.cooldown_ms = hint.cooldown_ms;
                if hint.expected_reset_at_ms.is_some() {
                    detection.matched_excerpt = bounded_excerpt(&joined);
                }
            }
            return Some(detection);
        }
        // Handle phrases split across two adjacent wrapped lines.
        if idx > 0 {
            let pair = format!("{} {}", candidate_lines[idx - 1], line);
            if let Some(detection) = match_candidate(&pair, provider_hint, now_ms) {
                return Some(detection);
            }
        }
    }

    None
}

/// Detects a usage-limit or rate-limit message in the bottom recent non-empty lines of a terminal
/// [`ScreenInput`], inferring provider from `input.title` when `provider_hint` is absent.
pub fn detect_usage_limit_in_screen(
    input: &ScreenInput,
    provider_hint: Option<UsageLimitProvider>,
    now_ms: u64,
) -> Option<UsageLimitDetection> {
    let effective_hint = provider_hint.or_else(|| {
        let from_title = UsageLimitProvider::from_hint(&input.title);
        (from_title != UsageLimitProvider::Unknown).then_some(from_title)
    });
    let mut recent: Vec<&str> = input
        .rows
        .iter()
        .rev()
        .map(String::as_str)
        .filter(|row| !row.trim().is_empty())
        .take(24)
        .collect();
    recent.reverse();
    let joined = recent.join("\n");
    detect_usage_limit(&joined, effective_hint, now_ms)
}

#[cfg(test)]
mod tests {
    use super::*;

    // 2027-01-02T12:00:00Z
    const NOW_MS: u64 = 1_798_891_200_000;

    #[test]
    fn civil_epoch_round_trip_and_leap_years() {
        // 2027-01-02T12:00:00Z
        assert_eq!(
            epoch_ms_from_utc_parts(2027, 1, 2, 12, 0, 0, 0, 0),
            Some(NOW_MS)
        );
        // Leap day 2024-02-29 is valid; 2027-02-29 is not.
        assert!(epoch_ms_from_utc_parts(2024, 2, 29, 0, 0, 0, 0, 0).is_some());
        assert!(epoch_ms_from_utc_parts(2027, 2, 29, 0, 0, 0, 0, 0).is_none());
        assert!(epoch_ms_from_utc_parts(2027, 13, 1, 0, 0, 0, 0, 0).is_none());
    }

    #[test]
    fn detects_claude_limit_messages_and_extracts_reset_hints() {
        // 1. Claude Code TUI banner with UTC wall-clock reset (same day, later than 12:00Z -> 17:00Z)
        let banner = "\x1b[33mYou've hit your limit\x1b[0m · resets 5pm (UTC)";
        let det = detect_usage_limit(banner, None, NOW_MS).expect("claude banner detected");
        assert_eq!(det.provider, UsageLimitProvider::Claude);
        assert_eq!(det.kind, UsageLimitKind::SessionWindow);
        assert_eq!(det.pattern_id, "claude_hit_limit");
        assert_eq!(
            det.expected_reset_at_ms,
            epoch_ms_from_utc_parts(2027, 1, 2, 17, 0, 0, 0, 0)
        );
        assert_eq!(det.cooldown_ms, Some(5 * MS_PER_HOUR));

        // 2. Wall-clock time already passed today (10am UTC when now is 12:00Z) rolls to tomorrow.
        let rolled = "You've hit your limit · resets 10am (UTC)";
        let det = detect_usage_limit(rolled, None, NOW_MS).unwrap();
        assert_eq!(
            det.expected_reset_at_ms,
            epoch_ms_from_utc_parts(2027, 1, 3, 10, 0, 0, 0, 0)
        );

        // 3. Ambiguous IANA timezone does not fabricate a guessed timestamp.
        let ambiguous = "You've hit your limit · resets 3:30pm (America/New_York)";
        let det = detect_usage_limit(ambiguous, None, NOW_MS).unwrap();
        assert_eq!(det.provider, UsageLimitProvider::Claude);
        assert_eq!(det.expected_reset_at_ms, None);

        // 4. Multi-line wrapped TUI box with relative cooldown on next line.
        let wrapped = "Claude usage limit reached.\nResets in 2h 15m.\n";
        let det = detect_usage_limit(wrapped, None, NOW_MS).unwrap();
        assert_eq!(det.provider, UsageLimitProvider::Claude);
        assert_eq!(det.cooldown_ms, Some(2 * MS_PER_HOUR + 15 * MS_PER_MIN));
        assert_eq!(
            det.expected_reset_at_ms,
            Some(NOW_MS + 2 * MS_PER_HOUR + 15 * MS_PER_MIN)
        );

        // 5. Weekly cap with ISO-8601 timestamp.
        let weekly = "You have exceeded your weekly usage limit. Resets at 2027-01-05T15:30:00Z.";
        let det = detect_usage_limit(weekly, Some(UsageLimitProvider::Claude), NOW_MS).unwrap();
        assert_eq!(det.provider, UsageLimitProvider::Claude);
        assert_eq!(det.kind, UsageLimitKind::WeeklyWindow);
        assert_eq!(
            det.expected_reset_at_ms,
            epoch_ms_from_utc_parts(2027, 1, 5, 15, 30, 0, 0, 0)
        );

        // 6. Anthropic API 429 JSON error.
        let api_err = r#"API Error: 429 {"type":"error","error":{"type":"rate_limit_error","message":"Rate limit exceeded. Retry after 90 seconds."}}"#;
        let det = detect_usage_limit(api_err, None, NOW_MS).unwrap();
        assert_eq!(det.provider, UsageLimitProvider::Claude);
        assert_eq!(det.kind, UsageLimitKind::RateLimit);
        assert_eq!(det.cooldown_ms, Some(90 * MS_PER_SEC));
        assert_eq!(det.expected_reset_at_ms, Some(NOW_MS + 90 * MS_PER_SEC));

        // 7. Month + day + UTC time without year rolls across year boundary if in the past.
        let dated = "You've hit your limit · resets Oct 15, 2pm (UTC)";
        let det = detect_usage_limit(dated, None, NOW_MS).unwrap();
        assert_eq!(
            det.expected_reset_at_ms,
            epoch_ms_from_utc_parts(2027, 10, 15, 14, 0, 0, 0, 0)
        );
    }

    #[test]
    fn detects_codex_limit_messages_and_extracts_reset_hints() {
        // 1. Codex CLI natural-language compound duration.
        let msg = "You've hit your usage limit. Upgrade to Pro or try again in 3 hours 12 minutes.";
        let det = detect_usage_limit(msg, None, NOW_MS).expect("codex usage limit detected");
        assert_eq!(det.provider, UsageLimitProvider::Codex);
        assert_eq!(det.pattern_id, "codex_usage_limit_reached");
        assert_eq!(det.cooldown_ms, Some(3 * MS_PER_HOUR + 12 * MS_PER_MIN));
        assert_eq!(
            det.expected_reset_at_ms,
            Some(NOW_MS + 3 * MS_PER_HOUR + 12 * MS_PER_MIN)
        );

        // 2. Codex 5-hour window with comma-separated duration.
        let five_h =
            "You have reached your Codex usage limit for this 5-hour window. Resets in 1 hour, 5 minutes.";
        let det = detect_usage_limit(five_h, None, NOW_MS).unwrap();
        assert_eq!(det.provider, UsageLimitProvider::Codex);
        assert_eq!(det.kind, UsageLimitKind::SessionWindow);
        assert_eq!(det.cooldown_ms, Some(MS_PER_HOUR + 5 * MS_PER_MIN));

        // 3. Codex JSON-RPC error with Unix epoch resets_at (seconds).
        let rpc_epoch = r#"{"error":{"code":"usage_limit_reached","resets_at":1798902000}}"#;
        let det = detect_usage_limit(rpc_epoch, None, NOW_MS).unwrap();
        assert_eq!(det.provider, UsageLimitProvider::Codex);
        assert_eq!(det.expected_reset_at_ms, Some(1_798_902_000_000));

        // 4. Codex JSON-RPC error with resets_in_seconds.
        let rpc_rel = r#"{"error":{"type":"usage_limit_reached","resets_in_seconds":1800}}"#;
        let det = detect_usage_limit(rpc_rel, None, NOW_MS).unwrap();
        assert_eq!(det.provider, UsageLimitProvider::Codex);
        assert_eq!(det.cooldown_ms, Some(1_800_000));
        assert_eq!(det.expected_reset_at_ms, Some(NOW_MS + 1_800_000));

        // 5. Codex explicit date + year + UTC.
        let dated = "You've hit your usage limit. Try again at Jan 3, 2027 09:00 UTC.";
        let det = detect_usage_limit(dated, None, NOW_MS).unwrap();
        assert_eq!(det.provider, UsageLimitProvider::Codex);
        assert_eq!(
            det.expected_reset_at_ms,
            epoch_ms_from_utc_parts(2027, 1, 3, 9, 0, 0, 0, 0)
        );

        // 6. Codex HTTP 429 with retry-after header.
        let http_429 = "Rate limit reached (HTTP 429): retry-after: 120";
        let det = detect_usage_limit(http_429, Some(UsageLimitProvider::Codex), NOW_MS).unwrap();
        assert_eq!(det.provider, UsageLimitProvider::Codex);
        assert_eq!(det.kind, UsageLimitKind::RateLimit);
        assert_eq!(det.cooldown_ms, Some(120_000));
        assert_eq!(det.expected_reset_at_ms, Some(NOW_MS + 120_000));
    }

    #[test]
    fn screen_detection_infers_provider_from_title_and_reads_bottom_lines() {
        let screen = ScreenInput {
            rows: vec![
                "Working on refactoring crates/ferryx-agent-accounts...".into(),
                "Edited 3 files.".into(),
                "You've hit your usage limit. Try again in 45m.".into(),
                "› Ask Codex to do anything".into(),
            ],
            title: "codex".into(),
        };
        let det = detect_usage_limit_in_screen(&screen, None, NOW_MS).unwrap();
        assert_eq!(det.provider, UsageLimitProvider::Codex);
        assert_eq!(det.cooldown_ms, Some(45 * MS_PER_MIN));
    }

    #[test]
    fn avoids_false_positives_on_code_prose_and_overage_billing() {
        let non_limits = [
            "pub fn check_rate_limit(tokens: u64) -> bool {",
            "let usage_limit_reached = false;",
            "// Handle 429 rate limit exceeded in client retry loop",
            "+++ b/src/rate_limiter.rs",
            "Compiled 42900 bytes in 1.2s",
            "Successfully completed all 18 tests.",
            "Enable overage billing to continue with pay as you go?",
            "quota_blocked_until_ms: None,",
        ];
        for sample in non_limits {
            assert_eq!(
                detect_usage_limit(sample, None, NOW_MS),
                None,
                "false positive on: {sample:?}"
            );
        }
    }

    #[test]
    fn parses_fixed_timezone_offsets_deterministically() {
        let kst = "You've hit your limit · resets 11pm (KST)";
        let det = detect_usage_limit(kst, None, NOW_MS).unwrap();
        // 2027-01-02 23:00 KST (UTC+9) == 2027-01-02 14:00 UTC
        assert_eq!(
            det.expected_reset_at_ms,
            epoch_ms_from_utc_parts(2027, 1, 2, 14, 0, 0, 0, 0)
        );

        let iso_offset = "Rate limit exceeded; resets at 2027-01-02T15:00:00+02:00";
        let det = detect_usage_limit(iso_offset, Some(UsageLimitProvider::Claude), NOW_MS).unwrap();
        // 15:00+02:00 == 13:00Z
        assert_eq!(
            det.expected_reset_at_ms,
            epoch_ms_from_utc_parts(2027, 1, 2, 13, 0, 0, 0, 0)
        );
    }
}
