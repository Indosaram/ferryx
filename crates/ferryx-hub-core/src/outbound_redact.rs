//! Masks secrets and personal data in text the hub sends out (Slack, Discord, Telegram) and in
//! the outbox rows those posts are made from. A masked value becomes `[redacted]` and keeps its
//! label (`코드 [redacted]`, `FERRYX_MACHINE_TOKEN=[redacted]`, `token=[redacted]`), so the
//! owner still sees what arrived. Inbox rows are never touched: agent tools read the raw mail.
//!
//! [`redact`] is idempotent: redacting a redacted text changes nothing.
use std::ops::Range;
use std::sync::LazyLock;

use regex::{Captures, Regex};
use serde_json::Value;
use sha2::{Digest, Sha256};
use sqlx::SqlitePool;

use crate::error::Result;
use crate::storage::WriteTx;

pub const REDACTED: &str = "[redacted]";

/// Env var with the owner's own address/phone strings, comma separated, masked wherever they appear.
pub const PII_LITERALS_ENV: &str = "FERRYX_HUB_PII_LITERALS";

/// Slack write methods whose `text` fields reach a channel.
const SLACK_POST_METHODS: [&str; 4] = [
    "chat.postMessage",
    "chat.update",
    "chat.postEphemeral",
    "chat.scheduleMessage",
];

/// Slack body fields that are shown to readers (screen readers included) and so get masked.
const SLACK_TEXT_KEYS: [&str; 5] = ["text", "alt_text", "fallback", "pretext", "title"];

/// How many characters away from a code label (`코드`, `OTP`, ...) a digit run is still a code.
const CODE_LABEL_REACH: usize = 24;
/// The same for the split `169-399` / `169 399` shape, which is specific enough to count with
/// a label anywhere in the paragraph: Slack's sign-in mail puts it a sentence after "code".
const SPLIT_CODE_LABEL_REACH: usize = 160;

fn regex(pattern: &str) -> Regex {
    Regex::new(pattern).expect("outbound redaction pattern compiles")
}

/// Token shapes masked whole. Their edges are checked against ASCII words only (see
/// [`replace_ascii_bounded`]), so a token right next to Hangul (`토큰xoxb-…`) is still found.
static TOKENS: LazyLock<Regex> = LazyLock::new(|| {
    regex(concat!(
        r"xox[a-z]-[A-Za-z0-9-]{8,}",
        r"|gh[pousr]_[A-Za-z0-9]{8,}",
        r"|github_pat_[A-Za-z0-9_]{8,}",
        r"|sk-[A-Za-z0-9_-]{8,}",
        r"|glpat-[A-Za-z0-9_-]{8,}",
        r"|AKIA[0-9A-Z]{16}",
        r"|eyJ[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}",
    ))
});
/// `Bearer <token>`: the scheme word stays.
static BEARER: LazyLock<Regex> =
    LazyLock::new(|| regex(r"(?i)(bearer[ \t]+)[A-Za-z0-9._~+/=-]{8,}"));
/// `NAME_TOKEN=`, `NAME_KEY: `, `NAME_SECRET=`, `DB_PASSWORD=` assignments (quoted or bare values).
static ENV_SECRETS: LazyLock<Regex> = LazyLock::new(|| {
    regex(
        r#"([A-Z][A-Z0-9_]*_(?:TOKEN|KEY|SECRET|PASSWORD|PASSWD|PWD)[ \t]*[=:][ \t]*)("[^"\n]*"|'[^'\n]*'|[^\s"'`\[][^\s"'`]*)"#,
    )
});
/// JSON members holding a secret (`"machine_token":"…"`, `"password": "…"`).
static JSON_SECRETS: LazyLock<Regex> = LazyLock::new(|| {
    regex(concat!(
        r#"(?i)("[a-z0-9_]*(?:token|secret|api_?key|access_?key|private_?key|password|passwd)""#,
        r#"[ \t]*:[ \t]*")([^"\\\[][^"\\]*)(")"#,
    ))
});
/// A `Cookie:` / `Set-Cookie:` header: the whole header value.
static COOKIE_HEADER: LazyLock<Regex> =
    LazyLock::new(|| regex(r"(?i)((?:set-)?cookie[ \t]*:[ \t]*)[^\n]+"));
/// Session cookies outside a header (`d=xoxd-…; d-s=…`, `sessionid=…`).
static SESSION_COOKIES: LazyLock<Regex> =
    LazyLock::new(|| regex(r"(?i)(^|[\s;,])((?:d|d-s|sid|[a-z_]*session[a-z_]*)=)([^;\s&,]{12,})"));
/// The password of `scheme://user:password@host`.
static URL_USERINFO: LazyLock<Regex> =
    LazyLock::new(|| regex(r"(?i)([a-z][a-z0-9+.-]*://[^\s/:@<>|\[\]()]+:)([^\s/@<>|\[\]()]+)(@)"));
/// Slack incoming-webhook URLs: everything after the kind is the secret.
static SLACK_WEBHOOK: LazyLock<Regex> = LazyLock::new(|| {
    regex(r#"(?i)(https?://hooks\.slack\.com/(?:services|workflows|triggers)/)([^\s<>|)"'\[]+)"#)
});
/// Names of URL parameters that carry a secret, matched lowercase with `-` read as `_`
/// (`x-api-token`, `X-Amz-Signature`).
static SECRET_PARAM_NAMES: LazyLock<Regex> = LazyLock::new(|| {
    regex(concat!(
        r"^(?:[a-z_]*token|code|[a-z_]*key|sig|[a-z_]*_sig|[a-z_]*signature|auth|session|magic",
        r"|otp|payment_key|[a-z_]*secret|auto_?login)$",
    ))
});
/// Names whose values are ids, searches, refs or paths the owner needs (a Drive file id, a
/// YouTube playlist, a search query, a branch), never masked for looking random.
static PLAIN_PARAM_NAMES: LazyLock<Regex> = LazyLock::new(|| {
    regex(concat!(
        r"^(?:id|list|q|query|search|keywords?|ref|branch|next|continue",
        r"|redirect(?:_uri|_url|_to)?|return(?:_to|_url|to)?)$",
    ))
});
/// Percent escapes, single or double encoded.
static PERCENT_ESCAPE: LazyLock<Regex> = LazyLock::new(|| regex(r"%(?:25)?([0-9A-Fa-f]{2})"));
/// A URL parameter in a query (`?a=`, `&a=`, `&amp;a=`) or a fragment (`#token=`); the value
/// ends before `)` so a markdown link survives.
static URL_PARAMS: LazyLock<Regex> =
    LazyLock::new(|| regex(r#"([?&#](?:amp;)?([A-Za-z0-9_.-]+)=)([^&#\s<>|)"'\[]+)"#));
/// The same inside a percent-encoded URL, such as a redirect target
/// (`target=https%3A%2F%2Fx%2F%3Fautologin%3D...`), single or double encoded. The value stops at
/// an encoded `&` or `#` and at the encoded `%` that would start a double-encoded one.
static ENCODED_URL_PARAMS: LazyLock<Regex> = LazyLock::new(|| {
    regex(concat!(
        r"(?i)(%(?:25)?(?:3F|26|23)([A-Za-z0-9_.-]+)%(?:25)?3D)",
        r"((?:[A-Za-z0-9_.~!*+-]|%(?:25)?(?:[013-9A-F][0-9A-F]|2[0-247-9A-F]))+)",
    ))
});
/// How long a random-looking parameter value must be to count as a secret whatever its name
/// (`t=` of a payment link, `od=` of a mail sign-in link).
const OPAQUE_PARAM_MIN: usize = 32;
/// The longest letter/digit run such a value must have, so `+`/`-`/`_`-joined words
/// (`rust+tokio+spawn`, `fix-ci-red-2026`) are not taken for a token.
const OPAQUE_RUN_MIN: usize = 12;
/// Password-like labels, an optional particle or label word (`비밀번호가`, `비밀번호 안내:`,
/// `password is`), and the value. The value needs a digit or symbol, so prose such as
/// "비밀번호를 변경하세요" or "password reset link" is left alone.
static PASSWORDS: LazyLock<Regex> = LazyLock::new(|| {
    regex(concat!(
        r"(?i)((?:임시[ \t]*)?비밀[ \t]*번호|비번|패스워드|password|passwd|passcode|pass[ \t]+code)",
        r"((?:[ \t]*(?:이|가|은|는|을|를|도))?(?:[ \t]*(?:안내|정보|확인|알림|발급|재설정|초기화))?",
        r"(?:[ \t]*(?:is|was|:|=|：|은|는|이|가|을|를))?[ \t]*)",
        r"([^\s가-힣<>,\[][^\s가-힣<>,]{3,})",
    ))
});
/// Korean mobile numbers (`010-1234-5678`, `01012345678`, `010.1234.5678`, `+82 10-1234-5678`).
static MOBILE: LazyLock<Regex> =
    LazyLock::new(|| regex(r"(?:\+82[- ]?|0)1[016789][-. ]?[0-9]{3,4}[-. ]?[0-9]{4}"));
/// A candidate code: 4-8 digits, or the `123-456` / `123 456` form a code is often shown in.
static CODE_DIGITS: LazyLock<Regex> = LazyLock::new(|| regex(r"[0-9]{3}[- ][0-9]{3}|[0-9]{4,8}"));
static CODE_LABELS: LazyLock<Regex> =
    LazyLock::new(|| regex(r"(?i)passcode|verification|verify|otp|2fa|code|코드|인증|보안"));
/// `code` / `코드` that names software, not a code: "Claude Code", "소스 코드", "코드 리뷰".
static SOFTWARE_CODE_BEFORE: LazyLock<Regex> =
    LazyLock::new(|| regex(r"(?i)(?:^|[^a-z])(?:claude|source|vs)[ \t]*$|소스[ \t]*$"));
static SOFTWARE_CODE_AFTER: LazyLock<Regex> =
    LazyLock::new(|| regex(r"(?i)^[ \t]*(?:review|base|리뷰|베이스)"));
/// Words around a number that make it a count or an identifier: `line 1234`, `PR 3790`, `2000 lines`.
static NOT_CODE_BEFORE: LazyLock<Regex> = LazyLock::new(|| {
    regex(r"(?i)(?:^|[^a-z])(?:lines?|pr|issue|pid|port|exit|step|round|attempt)[ \t]*$")
});
static NOT_CODE_AFTER: LazyLock<Regex> =
    LazyLock::new(|| regex(r"(?i)^[ \t]*(?:lines?|bytes?|files?|줄)(?:[^a-z]|$)"));
/// A month name right before a number: `Dec 2026` is a year.
static MONTH_BEFORE: LazyLock<Regex> = LazyLock::new(|| {
    regex(r"(?i)(?:^|[^a-z])(?:jan|feb|mar|apr|may|jun|jul|aug|sep|oct|nov|dec)[a-z]*\.?,?[ \t]+$")
});
/// A currency right after a number: `1500 USD` is an amount.
static CURRENCY_AFTER: LazyLock<Regex> = LazyLock::new(|| {
    regex(r"(?i)^[ \t]?(?:usd|krw|eur|jpy|gbp|won|dollars?|원|달러|엔|유로)(?:[^a-z]|$)")
});

/// [`redact`] with the owner's literals read from [`PII_LITERALS_ENV`].
pub fn redact(text: &str) -> String {
    let literals = crate::hub_env::var(PII_LITERALS_ENV).unwrap_or_default();
    redact_with(text, &literals)
}

/// Masks every secret and personal-data shape in `text`, plus each non-empty entry of the
/// comma-separated `literals`.
pub fn redact_with(text: &str, literals: &str) -> String {
    let mut out = text.to_owned();
    for literal in literals
        .split(',')
        .map(str::trim)
        .filter(|literal| !literal.is_empty())
    {
        out = replace_outside_redactions(&out, literal);
    }
    let keep_label = format!("${{1}}{REDACTED}");
    let keep_both = format!("${{1}}{REDACTED}${{3}}");
    out = replace_ascii_bounded(&out, &COOKIE_HEADER, |caps| {
        format!("{}{REDACTED}", &caps[1])
    });
    out = SESSION_COOKIES
        .replace_all(&out, |caps: &Captures| {
            // `d=2026-12-14T03:06:00Z` is a timestamp, not a cookie.
            if caps[3]
                .chars()
                .all(|c| c.is_ascii_digit() || ":.TZ+-".contains(c))
            {
                caps[0].to_owned()
            } else {
                format!("{}{}{REDACTED}", &caps[1], &caps[2])
            }
        })
        .into_owned();
    out = SLACK_WEBHOOK
        .replace_all(&out, keep_label.as_str())
        .into_owned();
    out = URL_USERINFO
        .replace_all(&out, keep_both.as_str())
        .into_owned();
    out = replace_ascii_bounded(&out, &BEARER, |caps| format!("{}{REDACTED}", &caps[1]));
    out = replace_ascii_bounded(&out, &TOKENS, |_| REDACTED.to_owned());
    out = replace_ascii_bounded(&out, &ENV_SECRETS, |caps| format!("{}{REDACTED}", &caps[1]));
    out = JSON_SECRETS
        .replace_all(&out, keep_both.as_str())
        .into_owned();
    out = mask_url_params(&out, &ENCODED_URL_PARAMS);
    out = mask_url_params(&out, &URL_PARAMS);
    out = replace_ascii_bounded(&out, &PASSWORDS, |caps| {
        let value = &caps[3];
        let has_separator = !caps[2].is_empty();
        if has_separator
            && value
                .chars()
                .any(|c| c.is_ascii_digit() || c.is_ascii_punctuation())
        {
            format!("{}{}{REDACTED}", &caps[1], &caps[2])
        } else {
            caps[0].to_owned()
        }
    });
    out = replace_numbers(&out, &MOBILE, standalone_number);
    let labels = code_labels(&out);
    replace_numbers(&out, &CODE_DIGITS, |text, range| {
        is_code(text, range, &labels)
    })
}

/// Masks the value of each `pattern` match (groups: 1 = everything up to the value, 2 = name,
/// 3 = value) that [`secret_param`] calls a secret. A `#name=value` counts only inside a URL,
/// so plain text such as `#key=value` stays.
fn mask_url_params(text: &str, pattern: &Regex) -> String {
    pattern
        .replace_all(text, |caps: &Captures| {
            let whole = caps.get(0).expect("group 0 always matches");
            let in_url = || {
                let before = &text[..whole.start()];
                let word = before
                    .rfind(|c: char| c.is_whitespace() || "<>|()\"'".contains(c))
                    .map_or(before, |at| &before[at + 1..]);
                word.contains("://")
            };
            if (!caps[1].starts_with('#') || in_url()) && secret_param(&caps[2], &caps[3]) {
                format!("{}{REDACTED}", &caps[1])
            } else {
                caps[0].to_owned()
            }
        })
        .into_owned()
}

/// A parameter is a secret by its name (`token`, `code`, `X-Amz-Signature`, ...) or because its
/// value has token entropy: once percent-decoded, at least [`OPAQUE_PARAM_MIN`] characters of a
/// base64 alphabet with upper case, lower case and digits and a letter/digit run of
/// [`OPAQUE_RUN_MIN`]. Plain names ([`PLAIN_PARAM_NAMES`]), paths and URLs (`/...`, `x://`),
/// hex ids (UUID, SHA, Notion) and joined words stay.
fn secret_param(name: &str, value: &str) -> bool {
    let name = name.to_ascii_lowercase().replace('-', "_");
    if SECRET_PARAM_NAMES.is_match(&name) {
        return true;
    }
    if PLAIN_PARAM_NAMES.is_match(&name) {
        return false;
    }
    let value = PERCENT_ESCAPE.replace_all(value, |caps: &Captures| {
        u8::from_str_radix(&caps[1], 16)
            .ok()
            .filter(u8::is_ascii)
            .map_or_else(|| caps[0].to_owned(), |byte| char::from(byte).to_string())
    });
    let longest_run = value
        .split(|c: char| !c.is_ascii_alphanumeric())
        .map(str::len)
        .max()
        .unwrap_or(0);
    value.len() >= OPAQUE_PARAM_MIN
        && !value.starts_with('/')
        && !value.contains("://")
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "_-=+/".contains(c))
        && value.chars().any(|c| c.is_ascii_digit())
        && value.chars().any(|c| c.is_ascii_uppercase())
        && value.chars().any(|c| c.is_ascii_lowercase())
        && longest_run >= OPAQUE_RUN_MIN
}

/// Replaces `literal` everywhere except inside an existing [`REDACTED`] marker, so a literal
/// that is part of the marker (`red`) cannot break it on a second pass.
fn replace_outside_redactions(text: &str, literal: &str) -> String {
    text.split(REDACTED)
        .map(|segment| segment.replace(literal, REDACTED))
        .collect::<Vec<_>>()
        .join(REDACTED)
}

/// Replaces each match of `pattern` that does not run on into an ASCII word on either side with
/// `replace(captures)`. Unlike `\b`, Hangul next to the match does not hide it.
fn replace_ascii_bounded(
    text: &str,
    pattern: &Regex,
    replace: impl Fn(&Captures) -> String,
) -> String {
    let mut out = String::with_capacity(text.len());
    let mut last = 0;
    for caps in pattern.captures_iter(text) {
        let whole = caps.get(0).expect("group 0 always matches");
        let joined_before = text[..whole.start()]
            .chars()
            .next_back()
            .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_');
        let joined_after = text[whole.end()..]
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphanumeric());
        if joined_before || joined_after {
            continue;
        }
        out.push_str(&text[last..whole.start()]);
        out.push_str(&replace(&caps));
        last = whole.end();
    }
    out.push_str(&text[last..]);
    out
}

/// Replaces the matches of `pattern` that `keep` accepts with [`REDACTED`].
fn replace_numbers(
    text: &str,
    pattern: &Regex,
    keep: impl Fn(&str, Range<usize>) -> bool,
) -> String {
    let mut out = String::with_capacity(text.len());
    let mut last = 0;
    for found in pattern.find_iter(text) {
        let range = found.range();
        if keep(text, range.clone()) {
            out.push_str(&text[last..range.start]);
            out.push_str(REDACTED);
            last = range.end;
        }
    }
    out.push_str(&text[last..]);
    out
}

/// The number at `range` stands alone: not part of a longer number, a word, a path segment
/// (`pull/3786`), a date, a time, a decimal or an amount.
fn standalone_number(text: &str, range: Range<usize>) -> bool {
    let mut before = text[..range.start].chars().rev();
    let mut after = text[range.end..].chars();
    let joins_number = |c: char| matches!(c, '-' | ':' | '.' | ',' | '/');
    let ok_before = match before.next() {
        None => true,
        Some('/') => false,
        Some(c) if c.is_ascii_alphanumeric() || matches!(c, '$' | '₩' | '#' | '_' | '+') => false,
        Some(c) if joins_number(c) => !before.next().is_some_and(|c| c.is_ascii_digit()),
        Some(_) => true,
    };
    let ok_after = match after.next() {
        None => true,
        Some(c) if c.is_ascii_alphanumeric() || "년월일시분초원개건명회%_".contains(c) => {
            false
        }
        Some(c) if joins_number(c) => !after.next().is_some_and(|c| c.is_ascii_digit()),
        Some(_) => true,
    };
    ok_before && ok_after
}

/// The byte ranges of the code labels in `text`. English labels count only as whole words
/// (`codex` is not one), and `code`/`코드` naming software ("Claude Code", "코드 리뷰") is skipped.
fn code_labels(text: &str) -> Vec<Range<usize>> {
    CODE_LABELS
        .find_iter(text)
        .filter(|label| {
            let word = label.as_str();
            let before = &text[..label.start()];
            let after = &text[label.end()..];
            let ascii_joined = |c: Option<char>| c.is_some_and(|c| c.is_ascii_alphanumeric());
            if word.is_ascii()
                && (ascii_joined(before.chars().next_back()) || ascii_joined(after.chars().next()))
            {
                return false;
            }
            let names_software = (word.eq_ignore_ascii_case("code") || word == "코드")
                && (SOFTWARE_CODE_BEFORE.is_match(tail(before, 12))
                    || SOFTWARE_CODE_AFTER.is_match(after));
            !names_software
        })
        .map(|label| label.range())
        .collect()
}

/// The digits at `range` are a code: a standalone number that is not a port, a year or an
/// amount, with a code label close enough.
fn is_code(text: &str, range: Range<usize>, labels: &[Range<usize>]) -> bool {
    if !standalone_number(text, range.clone()) {
        return false;
    }
    let digits = &text[range.clone()];
    let before = &text[..range.start];
    // `localhost:8080` is a port; only a label right before the colon (`코드:123456`) makes a code.
    if before.ends_with(':') && !labels.iter().any(|label| label.end + 1 == range.start) {
        return false;
    }
    if digits.len() == 4
        && (digits.starts_with("19") || digits.starts_with("20"))
        && MONTH_BEFORE.is_match(tail(before, 16))
    {
        return false;
    }
    let after = &text[range.end..];
    if CURRENCY_AFTER.is_match(after)
        || NOT_CODE_AFTER.is_match(after)
        || NOT_CODE_BEFORE.is_match(tail(before, 12))
    {
        return false;
    }
    let reach = if digits.contains(['-', ' ']) {
        SPLIT_CODE_LABEL_REACH
    } else {
        CODE_LABEL_REACH
    };
    labels.iter().any(|label| {
        let gap = if label.end <= range.start {
            &text[label.end..range.start]
        } else if label.start >= range.end {
            &text[range.end..label.start]
        } else {
            return false;
        };
        gap.chars().count() <= reach
    })
}

/// The last `chars` characters of `text`.
fn tail(text: &str, chars: usize) -> &str {
    let start = text
        .char_indices()
        .rev()
        .nth(chars.saturating_sub(1))
        .map_or(0, |(index, _)| index);
    &text[start..]
}

/// Redacts every text string of a Slack write body (`text`, `blocks[*].text.text`, rich-text
/// `elements[*].text`, image `alt_text`, legacy `attachments[*].fallback/pretext/title`, ...).
/// Other methods and fields (channel, ts, button values) are untouched.
pub fn redact_slack_body(method: &str, body: &mut Value) {
    if SLACK_POST_METHODS.contains(&method) {
        redact_text_fields(body);
    }
}

/// How many stored rows one [`scrub_stored`] transaction reads and rewrites at most.
const SCRUB_BATCH: i64 = 500;

/// Version of the rules [`scrub_stored`] applies. Bump it whenever [`redact`] or
/// `cron_remediate::redact_token` starts masking something it did not mask before, so the next
/// hub start rescans the stored copies once.
const SCRUB_VERSION: u32 = 1;

/// `hub_meta` key of the [`scrub_marker`] the last complete [`scrub_stored`] pass ran under.
const SCRUB_MARKER_KEY: &str = "outbound_scrub_marker";

/// The rule set a scrub pass ran under: [`SCRUB_VERSION`] plus a digest of the owner's
/// [`PII_LITERALS_ENV`] literals (order, blanks and repeats ignored), since a new literal also
/// needs one more pass.
fn scrub_marker(literals: &str) -> String {
    let mut kept: Vec<&str> = literals
        .split(',')
        .map(str::trim)
        .filter(|literal| !literal.is_empty())
        .collect();
    kept.sort_unstable();
    kept.dedup();
    format!(
        "v{SCRUB_VERSION}:{:x}",
        Sha256::digest(kept.join(",").as_bytes())
    )
}

/// How a stored outbound copy is laid out in its column.
#[derive(Clone, Copy)]
enum StoredShape {
    /// Plain message text.
    Text,
    /// A JSON array of the chunk texts a retry replays (`chat_outbox.send_chunks_json`).
    Chunks,
    /// Slack blocks or Telegram keyboard JSON; only reader-visible text fields are masked.
    Blocks,
}

/// Every column that keeps a copy of text the hub sent out, with the rows it may rewrite.
/// Inbox rows and user-authored transcript rows are not listed: they are never rewritten.
const STORED_COPIES: [(&str, &str, &str, StoredShape); 5] = [
    ("chat_outbox", "text", "", StoredShape::Text),
    ("chat_outbox", "send_chunks_json", "", StoredShape::Chunks),
    ("chat_outbox", "blocks_json", "", StoredShape::Blocks),
    (
        "messages",
        "content",
        " AND role = 'assistant'",
        StoredShape::Text,
    ),
    (
        "cron_remediation_outcomes",
        "message",
        "",
        StoredShape::Text,
    ),
];

/// Builds before outbound redaction kept codes, tokens and personal data in the outbox, the
/// assistant transcript and the cron outcome lines (and builds before 2026.1028.1 kept one-time
/// `--owner-token` values there). Rewrites every stored copy through [`redact`] plus
/// `cron_remediate::redact_token`, 500 rows per transaction in rowid order. Runs at hub start,
/// once per rule set ([`scrub_marker`], kept in `hub_meta`): every later write of these columns
/// is masked before it is stored, so a restart under the same rules skips the scan. Returns how
/// many rows changed.
pub async fn scrub_stored(pool: &SqlitePool) -> Result<u64> {
    let literals = crate::hub_env::var(PII_LITERALS_ENV).unwrap_or_default();
    let marker = scrub_marker(&literals);
    let done: Option<String> = sqlx::query_scalar("SELECT value FROM hub_meta WHERE key = ?")
        .bind(SCRUB_MARKER_KEY)
        .fetch_optional(pool)
        .await?;
    if done.as_deref() == Some(marker.as_str()) {
        return Ok(0);
    }
    let mut changed = 0;
    for (table, column, filter, shape) in STORED_COPIES {
        let select = format!(
            "SELECT rowid, {column} FROM {table} WHERE rowid > ? AND {column} IS NOT NULL{filter} \
             ORDER BY rowid LIMIT {SCRUB_BATCH}"
        );
        let mut after = 0_i64;
        loop {
            let mut tx = pool.begin_write().await?;
            let rows: Vec<(i64, String)> = sqlx::query_as(&select)
                .bind(after)
                .fetch_all(&mut *tx)
                .await?;
            let Some(&(last, _)) = rows.last() else {
                break;
            };
            for (rowid, stored) in &rows {
                let Some(clean) = scrub_copy(stored, shape, &literals) else {
                    continue;
                };
                // `OR IGNORE`: an outcome line can mask to one already stored for the same
                // problem (`UNIQUE(problem_id, message)`); that raw duplicate is dropped below.
                let updated = sqlx::query(&format!(
                    "UPDATE OR IGNORE {table} SET {column} = ? WHERE rowid = ?"
                ))
                .bind(&clean)
                .bind(rowid)
                .execute(&mut *tx)
                .await?;
                if updated.rows_affected() == 0 {
                    sqlx::query(&format!("DELETE FROM {table} WHERE rowid = ?"))
                        .bind(rowid)
                        .execute(&mut *tx)
                        .await?;
                }
                changed += 1;
            }
            tx.commit().await?;
            if (rows.len() as i64) < SCRUB_BATCH {
                break;
            }
            after = last;
        }
    }
    sqlx::query(
        "INSERT INTO hub_meta(key, value) VALUES(?, ?)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
    )
    .bind(SCRUB_MARKER_KEY)
    .bind(&marker)
    .execute(pool)
    .await?;
    Ok(changed)
}

/// The masked form of one stored value, or `None` when it is already clean (or is JSON this
/// build cannot read, which is left as it is rather than broken).
fn scrub_copy(stored: &str, shape: StoredShape, literals: &str) -> Option<String> {
    let text = |raw: &str| redact_with(&redact_token(raw), literals);
    match shape {
        StoredShape::Text => Some(text(stored)).filter(|clean| clean != stored),
        StoredShape::Chunks => {
            let chunks: Vec<String> = serde_json::from_str(stored).ok()?;
            let clean: Vec<String> = chunks.iter().map(String::as_str).map(text).collect();
            if clean == chunks {
                return None;
            }
            serde_json::to_string(&clean).ok()
        }
        StoredShape::Blocks => {
            let blocks: Value = serde_json::from_str(stored).ok()?;
            let mut clean = blocks.clone();
            redact_text_fields(&mut clean);
            (clean != blocks).then(|| clean.to_string())
        }
    }
}

/// Line openings that are agent mode banners or routing preambles, never part of an answer.
const SCAFFOLD_LINE_PREFIXES: [&str; 3] = [
    "ULTRAWORK MODE ENABLED",
    "ULW-PLAN MODE ENABLED",
    "I read this as ",
];
/// `<thinking>` / `<analysis>` blocks; an unclosed one runs to the end of the text.
static SCAFFOLD_BLOCKS: LazyLock<Regex> = LazyLock::new(|| {
    regex(r"(?is)<\s*(?:thinking|analysis)\b[^>]*>.*?(?:<\s*/\s*(?:thinking|analysis)\s*>|$)")
});
static SILENT_TAG: LazyLock<Regex> = LazyLock::new(|| regex(r"\[SILENT\]"));
/// A handoff label (`Ask:`, `**For you:**`, `Now**:`), capitalized as the template writes it.
static HANDOFF_LABEL: LazyLock<Regex> =
    LazyLock::new(|| regex(r"\*{0,2}\b(Ask|For you|Now|Next)\*{0,2}:\*{0,2}"));

/// Removes agent scaffolding from a reply: mode banners and `I read this as ...` lines,
/// `<thinking>`/`<analysis>` blocks, `[SILENT]` tags, and a handoff block (`Ask:` / `For you:`
/// / `Now:` / `Next:`, at least two of them, starting a line) of which only the `For you` report
/// is kept. A reply without scaffolding comes back unchanged; an empty result means the reply
/// was scaffolding only and nothing should be posted.
pub fn strip_scaffolding(text: &str) -> String {
    let without_blocks = SCAFFOLD_BLOCKS.replace_all(text, "");
    let without_tags = SILENT_TAG.replace_all(&without_blocks, "");
    let mut changed = without_tags != text;
    let mut paragraphs = Vec::new();
    for paragraph in without_tags.split("\n\n") {
        let stripped = strip_scaffold_paragraph(paragraph);
        if stripped == paragraph {
            paragraphs.push(stripped);
        } else {
            changed = true;
            if !stripped.trim().is_empty() {
                paragraphs.push(stripped);
            }
        }
    }
    if changed {
        paragraphs.join("\n\n").trim().to_owned()
    } else {
        text.to_owned()
    }
}

/// One paragraph without banner lines and with a handoff block reduced to its `For you` report.
fn strip_scaffold_paragraph(paragraph: &str) -> String {
    let lines: Vec<&str> = paragraph
        .split('\n')
        .filter(|line| {
            let line = line.trim_start();
            !SCAFFOLD_LINE_PREFIXES
                .iter()
                .any(|prefix| line.starts_with(prefix))
        })
        .collect();
    let block_start = lines.iter().position(|line| {
        HANDOFF_LABEL
            .find(line.trim_start())
            .is_some_and(|label| label.start() == 0)
    });
    let Some(block_start) = block_start else {
        return lines.join("\n");
    };
    let block = lines[block_start..].join("\n");
    // Labels inside prose (`see the docs:Now:`) do not count: one must follow whitespace.
    let labels: Vec<(String, Range<usize>)> = HANDOFF_LABEL
        .captures_iter(&block)
        .filter_map(|caps| {
            let whole = caps.get(0)?;
            let starts_clean = block[..whole.start()]
                .chars()
                .next_back()
                .is_none_or(char::is_whitespace);
            starts_clean.then(|| (caps[1].to_owned(), whole.range()))
        })
        .collect();
    let mut distinct: Vec<&str> = labels.iter().map(|(name, _)| name.as_str()).collect();
    distinct.sort_unstable();
    distinct.dedup();
    if distinct.len() < 2 {
        return lines.join("\n");
    }
    let report = labels
        .iter()
        .position(|(name, _)| name == "For you")
        .map(|index| {
            let start = labels[index].1.end;
            let end = labels
                .get(index + 1)
                .map_or(block.len(), |(_, range)| range.start);
            block[start..end]
                .trim_matches(|c: char| c == '*' || c == '—' || c.is_whitespace())
                .to_owned()
        })
        .unwrap_or_default();
    let mut kept: Vec<&str> = lines[..block_start].to_vec();
    if !report.is_empty() {
        kept.push(&report);
    }
    kept.join("\n")
}

fn redact_text_fields(value: &mut Value) {
    match value {
        Value::Object(map) => {
            for (key, field) in map.iter_mut() {
                match field {
                    Value::String(text) if SLACK_TEXT_KEYS.contains(&key.as_str()) => {
                        *text = redact(text);
                    }
                    _ => redact_text_fields(field),
                }
            }
        }
        Value::Array(items) => items.iter_mut().for_each(redact_text_fields),
        _ => {}
    }
}

const TOKEN_FLAG: &str = "--owner-token ";

/// What a redacted owner token reads as.
const REDACTED_TOKEN: &str = "<redacted>";

/// Replaces every `--owner-token <value>` with `--owner-token <redacted>`. Idempotent.
pub fn redact_token(message: &str) -> String {
    let mut out = String::with_capacity(message.len());
    let mut rest = message;
    while let Some(at) = rest.find(TOKEN_FLAG) {
        let start = at + TOKEN_FLAG.len();
        let end = rest[start..]
            .find(char::is_whitespace)
            .map_or(rest.len(), |offset| start + offset);
        out.push_str(&rest[..start]);
        out.push_str(REDACTED_TOKEN);
        rest = &rest[end..];
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn seed(pool: &SqlitePool, sql: &str) {
        sqlx::query(sql).execute(pool).await.unwrap();
    }

    #[tokio::test]
    async fn scrub_stored_rewrites_every_outbound_copy_once() {
        let pool = crate::storage::memory().await.unwrap();
        seed(&pool, r#"INSERT INTO chat_outbox(id, session_key, platform, text, created_at, send_chunks_json, blocks_json)
            VALUES (1, 'slack:C1', 'slack', 'Slack 확인 코드 169399', '2026-12-14',
                    '["FERRYX_MACHINE_TOKEN=abc123def456ghi"]',
                    '[{"type":"section","text":{"type":"mrkdwn","text":"임시비밀번호 3786349"}}]'),
                   (2, 'slack:C1', 'slack', 'PR #3786 merged at 2026-12-14 03:06', '2026-12-14', 'not json 483920', NULL)"#).await;
        seed(
            &pool,
            "INSERT INTO messages(id, session_key, role, content) VALUES
            ('a1', 'slack:C1', 'assistant', 'token xoxb-1234567890-abcdef'),
            ('u1', 'slack:C1', 'user', '인증번호 483920 왔어')",
        )
        .await;
        seed(
            &pool,
            "INSERT INTO cron_remediation_outcomes(problem_id, job_id, message, created_at)
            VALUES (7, 'job', 'job: Bearer abcdefghijklmnop', '2026-12-14')",
        )
        .await;

        assert_eq!(
            scrub_stored(&pool).await.unwrap(),
            5,
            "3 outbox columns, 1 reply, 1 outcome"
        );
        assert_eq!(
            scrub_stored(&pool).await.unwrap(),
            0,
            "the second run changes nothing"
        );

        let (text, chunks, blocks): (String, String, String) = sqlx::query_as(
            "SELECT text, send_chunks_json, blocks_json FROM chat_outbox WHERE id = 1",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        eprintln!("scrubbed outbox row: {text} | {chunks} | {blocks}");
        assert_eq!(text, "Slack 확인 코드 [redacted]");
        assert_eq!(chunks, r#"["FERRYX_MACHINE_TOKEN=[redacted]"]"#);
        assert!(
            blocks.contains(REDACTED) && !blocks.contains("3786349"),
            "{blocks}"
        );
        let blocks: Value = serde_json::from_str(&blocks).unwrap();
        assert_eq!(blocks[0]["type"], "section", "the block layout is kept");

        let (clean, unreadable): (String, String) =
            sqlx::query_as("SELECT text, send_chunks_json FROM chat_outbox WHERE id = 2")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(clean, "PR #3786 merged at 2026-12-14 03:06");
        assert_eq!(
            unreadable, "not json 483920",
            "unreadable JSON is left, not broken"
        );

        let reply: String = sqlx::query_scalar("SELECT content FROM messages WHERE id = 'a1'")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(reply, "token [redacted]");
        let owner: String = sqlx::query_scalar("SELECT content FROM messages WHERE id = 'u1'")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(
            owner, "인증번호 483920 왔어",
            "owner-authored rows are never rewritten"
        );
        let outcome: String = sqlx::query_scalar("SELECT message FROM cron_remediation_outcomes")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(outcome, "job: Bearer [redacted]");
    }

    #[tokio::test]
    async fn scrub_stored_walks_every_batch() {
        let pool = crate::storage::memory().await.unwrap();
        let rows = 2 * SCRUB_BATCH + 3;
        sqlx::query(
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < ?)
             INSERT INTO chat_outbox(session_key, platform, text, created_at)
             SELECT 'slack:C1', 'slack', '인증번호 ' || (100000 + i), '2026-12-14' FROM n",
        )
        .bind(rows)
        .execute(&pool)
        .await
        .unwrap();
        assert_eq!(scrub_stored(&pool).await.unwrap(), rows as u64);
        let raw: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM chat_outbox WHERE text != '인증번호 [redacted]'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(raw, 0);
        assert_eq!(scrub_stored(&pool).await.unwrap(), 0);
    }

    /// Two outcome lines of one problem that differ only in the secret mask to the same line;
    /// `UNIQUE(problem_id, message)` keeps one, and the raw duplicate does not survive.
    #[tokio::test]
    async fn scrub_stored_drops_an_outcome_that_masks_to_a_duplicate() {
        let pool = crate::storage::memory().await.unwrap();
        seed(
            &pool,
            "INSERT INTO cron_remediation_outcomes(problem_id, job_id, message, created_at)
            VALUES (7, 'job', 'job: token xoxb-aaaaaaaaaa1', '2026-12-14'),
                   (7, 'job', 'job: token xoxb-bbbbbbbbbb2', '2026-12-14')",
        )
        .await;
        assert_eq!(scrub_stored(&pool).await.unwrap(), 2);
        let lines: Vec<String> =
            sqlx::query_scalar("SELECT message FROM cron_remediation_outcomes")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert_eq!(lines, vec!["job: token [redacted]".to_owned()]);
        assert_eq!(scrub_stored(&pool).await.unwrap(), 0);
    }

    /// A pass is recorded under its rule set: a restart under the same rules skips the scan, and
    /// a new rule version (or a new owner literal) scans once more.
    #[tokio::test]
    async fn scrub_stored_scans_once_per_rule_set() {
        let pool = crate::storage::memory().await.unwrap();
        let dirty = "INSERT INTO chat_outbox(session_key, platform, text, created_at)
            VALUES ('slack:C1', 'slack', '인증번호 483920', '2026-12-14')";
        seed(&pool, dirty).await;
        assert_eq!(scrub_stored(&pool).await.unwrap(), 1);
        let marker: String = sqlx::query_scalar("SELECT value FROM hub_meta WHERE key = ?")
            .bind(SCRUB_MARKER_KEY)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert!(
            marker.starts_with(&format!("v{SCRUB_VERSION}:")),
            "{marker}"
        );

        // A row this scan never saw stays as it is: under the same rules nothing is rescanned.
        seed(&pool, dirty).await;
        assert_eq!(scrub_stored(&pool).await.unwrap(), 0);

        sqlx::query("UPDATE hub_meta SET value = 'v0:older-rules' WHERE key = ?")
            .bind(SCRUB_MARKER_KEY)
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(
            scrub_stored(&pool).await.unwrap(),
            1,
            "new rules scan again"
        );
        let raw: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM chat_outbox WHERE text != '인증번호 [redacted]'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(raw, 0);
        assert_eq!(scrub_stored(&pool).await.unwrap(), 0);
    }

    #[test]
    fn the_scrub_marker_names_the_version_and_the_literal_set() {
        assert_eq!(scrub_marker(" b, a,,a "), scrub_marker("a,b"));
        assert_ne!(scrub_marker("a"), scrub_marker("a,b"));
        assert_ne!(scrub_marker(""), scrub_marker("a"));
        assert!(scrub_marker("a").starts_with(&format!("v{SCRUB_VERSION}:")));
    }

    /// Audit samples (banners, handoff blocks, tags, reasoning blocks) lose their scaffolding,
    /// and stripping twice changes nothing.
    #[test]
    fn strip_scaffolding_removes_audit_samples() {
        for (raw, want) in [
            ("ULTRAWORK MODE ENABLED!\n\n배포를 마쳤어요.", "배포를 마쳤어요."),
            ("ULW-PLAN MODE ENABLED\n계획을 올렸어요.", "계획을 올렸어요."),
            (
                "I read this as a fix request - patch it. I'll stop when tests pass.\n\nFixed the retry.",
                "Fixed the retry.",
            ),
            (
                "Ask: x - wanted: y. For you: 사진 3장 보냈어요. Now: a. Next: b.\n\n확인은 아직이에요.",
                "사진 3장 보냈어요.\n\n확인은 아직이에요.",
            ),
            (
                "**Ask:** 저장 — **For you:** 15장 저장했어요. **Now:** 완료. **Next:** 없음.",
                "15장 저장했어요.",
            ),
            (
                "정리했어요.\nAsk: digest - wanted: short list.\nFor you: 3 items left.\nNow: none.\nNext: none.",
                "정리했어요.\n3 items left.",
            ),
            ("Now: verifying.\nNext: report.", ""),
            ("알림을 끌게요. [SILENT]", "알림을 끌게요."),
            ("[SILENT]\n\n", ""),
            (
                "<thinking>Need exact count. Max 150. Good.</thinking>\n요약: 2건이에요.",
                "요약: 2건이에요.",
            ),
            ("<analysis>draft\n\nmore draft</analysis>완료했어요.", "완료했어요."),
            ("답입니다.\n<analysis>never closed", "답입니다."),
        ] {
            let once = strip_scaffolding(raw);
            eprintln!("strip_scaffolding: {raw:?} => {once:?}");
            assert_eq!(once, want, "{raw}");
            assert_eq!(strip_scaffolding(&once), once, "second pass of {raw}");
        }
    }

    /// Normal answers come back byte for byte, including ones that say `Next` or use one label.
    #[test]
    fn strip_scaffolding_leaves_plain_answers_untouched() {
        for raw in [
            "Next week the invoice is due.\n\n  Indented line kept.\n",
            "Next: deploy the fix after review.",
            "Ask me anything.",
            "I read the logs: the retry ran twice.",
            "오늘 할 일 3건이에요.\n- 배포\n- 정산\n- 답장",
            "See the docs:Now: and Next: are template words.",
            "",
        ] {
            assert_eq!(strip_scaffolding(raw), raw, "{raw:?}");
        }
    }

    fn masked(text: &str) -> String {
        let once = redact_with(text, "");
        eprintln!("redact: {text:?} => {once:?}");
        once
    }

    /// Every sample is checked once and again on its own output, so idempotency is covered too.
    fn check(cases: &[(&str, &str)]) {
        for (raw, want) in cases {
            let once = masked(raw);
            assert_eq!(once, *want, "{raw}");
            assert_eq!(redact_with(&once, ""), once, "second pass of {raw}");
        }
    }

    #[test]
    fn korean_password_values_after_particles_and_labels_are_masked() {
        check(&[
            (
                "임시 비밀번호가 3786349로 발급되었습니다",
                "임시 비밀번호가 [redacted]로 발급되었습니다",
            ),
            (
                "비밀번호가 3786349로 바뀌었어요",
                "비밀번호가 [redacted]로 바뀌었어요",
            ),
            (
                "비밀번호를 3786349로 변경했어요",
                "비밀번호를 [redacted]로 변경했어요",
            ),
            ("비밀번호 안내: 3786349", "비밀번호 안내: [redacted]"),
            ("password: sgq3Lap!v.", "password: [redacted]"),
            ("the password is hunter2", "the password is [redacted]"),
            ("비번은 abcd1234!", "비번은 [redacted]"),
            ("DB_PASSWORD=Abcd1234", "DB_PASSWORD=[redacted]"),
            ("SMTP_PASSWORD: hunter22", "SMTP_PASSWORD: [redacted]"),
            ("MYSQL_PWD='s3cret!'", "MYSQL_PWD=[redacted]"),
        ]);
    }

    #[test]
    fn credentials_in_urls_headers_and_json_are_masked() {
        check(&[
            (
                "Slack 세션 토큰 xoxc-1234567890-abcdefghijkl",
                "Slack 세션 토큰 [redacted]",
            ),
            ("토큰xoxb-1234567890-abcdefgh", "토큰[redacted]"),
            ("키 AKIAIOSFODNN7EXAMPLE를 사용", "키 [redacted]를 사용"),
            (
                "clone https://x-access-token:ghs_abcdefghijklmnop1234@github.com/o/r.git",
                "clone https://x-access-token:[redacted]@github.com/o/r.git",
            ),
            (
                "https://user:Sup3rSecret99@git.example.com/r.git",
                "https://user:[redacted]@git.example.com/r.git",
            ),
            (
                "<https://hooks.slack.com/services/T000/B000/XXXXXXXXXXXXXXXXXXXXXXXX|webhook>",
                "<https://hooks.slack.com/services/[redacted]|webhook>",
            ),
            (
                "FERRYX_MACHINE_TOKEN: abc123def456",
                "FERRYX_MACHINE_TOKEN: [redacted]",
            ),
            (
                r#"{"machine_token":"abc123def456"}"#,
                r#"{"machine_token":"[redacted]"}"#,
            ),
            (
                "[링크](https://x.com/magic?token=abc123)",
                "[링크](https://x.com/magic?token=[redacted])",
            ),
        ]);
    }

    #[test]
    fn split_codes_and_dotted_phones_are_masked() {
        check(&[
            ("Slack 확인 코드 169399", "Slack 확인 코드 [redacted]"),
            ("코드: 169 399", "코드: [redacted]"),
            (
                "Your Slack confirmation code is below. Enter it in your open browser window \
                 and we will help you get signed in. 169-399",
                "Your Slack confirmation code is below. Enter it in your open browser window \
                 and we will help you get signed in. [redacted]",
            ),
            (
                "+82-10-1234-5678 / 010.1234.5678",
                "[redacted] / [redacted]",
            ),
            (
                "인증번호 [123456]를 입력하세요",
                "인증번호 [[redacted]]를 입력하세요",
            ),
        ]);
    }

    #[test]
    fn numbers_that_are_not_codes_are_left_alone() {
        for text in [
            "인증 1234건",
            "PR 3786 코드 리뷰 완료",
            "PR https://github.com/Indosaram/ferryx/pull/3786 코드 리뷰 요청",
            "codex lane 48213 시작",
            "Claude Code 세션 4821 종료",
            "Dec 2026 verification report",
            "1500 USD verification fee",
            "d=2026-12-14T03:06:00Z 갱신",
            "localhost:8080 code",
            "about 2000 lines of code",
            "line 1234 of the code",
            "코드 리뷰 3건 완료, PR 3790",
            "exit code 101",
            "<@U0C9ST69M8B> 2026-12-14 03:06 170,000원 ts 1700000000.000001 code",
        ] {
            assert_eq!(masked(text), text);
        }
    }

    #[test]
    fn literals_inside_the_marker_stay_intact() {
        let once = redact_with("a red car", "red");
        eprintln!("redact literal red: \"a red car\" => {once:?}");
        assert_eq!(once, "a [redacted] car");
        assert_eq!(redact_with(&once, "red"), once);
        assert_eq!(
            redact_with("a [redacted] car", "red,acted"),
            "a [redacted] car"
        );
    }

    #[test]
    fn verification_codes_next_to_a_label_are_masked() {
        for (raw, want) in [
            ("Slack 확인 코드 169399", "Slack 확인 코드 [redacted]"),
            (
                "인증번호 [123456]를 입력하세요",
                "인증번호 [[redacted]]를 입력하세요",
            ),
            (
                "Your verification code is 4821",
                "Your verification code is [redacted]",
            ),
            ("169399 is your Slack code", "[redacted] is your Slack code"),
            ("Atlassian 코드: 169-399", "Atlassian 코드: [redacted]"),
            ("보안코드:83920111", "보안코드:[redacted]"),
            ("OTP 0042", "OTP [redacted]"),
        ] {
            assert_eq!(masked(raw), want, "{raw}");
        }
    }

    #[test]
    fn passwords_keep_their_label() {
        assert_eq!(masked("임시비밀번호 3786349"), "임시비밀번호 [redacted]");
        assert_eq!(
            masked("임시비밀번호는 3786349입니다"),
            "임시비밀번호는 [redacted]입니다"
        );
        assert_eq!(masked("password: sgq3Lap!v"), "password: [redacted]");
        assert_eq!(
            masked("공용 비밀번호 Kr2fBGE7x"),
            "공용 비밀번호 [redacted]"
        );
        assert_eq!(masked("Passcode = hunter2"), "Passcode = [redacted]");
    }

    #[test]
    fn env_assignments_and_token_shapes_are_masked() {
        assert_eq!(
            masked("FERRYX_MACHINE_TOKEN=abc123def456 ferryx-cli run"),
            "FERRYX_MACHINE_TOKEN=[redacted] ferryx-cli run"
        );
        assert_eq!(
            masked("export OPENAI_API_KEY='sk-xyz'"),
            "export OPENAI_API_KEY=[redacted]"
        );
        assert_eq!(
            masked("STRIPE_SECRET=\"whsec abc\""),
            "STRIPE_SECRET=[redacted]"
        );
        assert_eq!(
            masked("Authorization: Bearer eyJhbGciOi.x"),
            "Authorization: Bearer [redacted]"
        );
        for token in [
            "xoxb-1234567890-abcdefgh",
            "xoxc-1234567890-abcdefgh",
            "xoxd-AbCdEf123456789",
            "sk-proj-abcdefghijkl",
            "ghp_abcdefghijklmnop1234",
            "gho_abcdefghijklmnop1234",
            "ghu_abcdefghijklmnop1234",
            "ghs_abcdefghijklmnop1234",
            "github_pat_11ABCDEFG_abcdefghijk",
            "AKIAIOSFODNN7EXAMPLE",
            "glpat-abcdefghij12345",
            "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0In0.c2lnbmF0dXJlLXZhbHVl",
        ] {
            assert_eq!(
                masked(&format!("값: {token} 끝")),
                "값: [redacted] 끝",
                "{token}"
            );
        }
    }

    #[test]
    fn cookies_magic_links_and_payment_urls_are_masked() {
        assert_eq!(masked("Cookie: d=xoxd-abc; b=1"), "Cookie: [redacted]");
        assert_eq!(
            masked("세션 d=QWERTYUIOPASDFGH; lc=1"),
            "세션 d=[redacted]; lc=1"
        );
        assert_eq!(
            masked("로그인: https://app.example.com/magic?token=abcDEF123&next=/home"),
            "로그인: https://app.example.com/magic?token=[redacted]&next=/home"
        );
        assert_eq!(
            masked("<https://pay.toss.im/x?paymentKey=tgen_2026&orderId=7|결제>"),
            "<https://pay.toss.im/x?paymentKey=[redacted]&orderId=7|결제>"
        );
        assert_eq!(
            masked("https://pin.it/a?code=99887766&auth=zz&sig=s1"),
            "https://pin.it/a?code=[redacted]&auth=[redacted]&sig=[redacted]"
        );
    }

    /// Shapes of the links task 31 found still unmasked in old bot posts (synthetic values of the
    /// same length and alphabet): a clone.is `#token=` fragment, a Pinterest sign-in mail link with
    /// an opaque `od=` and an autologin token inside the percent-encoded `target=`, and a payment
    /// link whose long `t=` sits next to `code=`.
    #[test]
    fn fragment_encoded_and_opaque_url_tokens_are_masked() {
        let token = "kQ7xZ2mN4pR8sT1vW3yB5_dF6gH9jK0lM2nP4qR6-sT";
        let od = "Vb8xR2pL".repeat(23);
        let user = "AbCdEfGhIjKlMnOpQrStUvWx";
        let pairs = [
            (
                format!("https://clone.is/AbCdEf123456#token={token}"),
                "https://clone.is/AbCdEf123456#token=[redacted]".to_owned(),
            ),
            (
                format!("<https://clone.is/AbCdEf123456#token={token}|Clone 열기>"),
                "<https://clone.is/AbCdEf123456#token=[redacted]|Clone 열기>".to_owned(),
            ),
            (
                format!("https://abcdefghijklm.co.kr/abcdefghijklmn?code=12345678&t={token}"),
                "https://abcdefghijklm.co.kr/abcdefghijklmn?code=[redacted]&t=[redacted]"
                    .to_owned(),
            ),
            (
                format!("https://abcdefghijklm.co.kr/abcdefghijklmn?code=1&amp;t={token} 예약"),
                "https://abcdefghijklm.co.kr/abcdefghijklmn?code=[redacted]&amp;t=[redacted] 예약"
                    .to_owned(),
            ),
            (
                format!(
                    "https://www.pinterest.com/email/click/?user_id={user}&od={od}%3D%3D\
                     &target=https%3A%2F%2Fwww.pinterest.com%2Fautologin%2F%3Fautologin_token%3D\
                     {token}%26next%3D%252Fhome%252Fpins"
                ),
                format!(
                    "https://www.pinterest.com/email/click/?user_id={user}&od=[redacted]\
                     &target=https%3A%2F%2Fwww.pinterest.com%2Fautologin%2F%3Fautologin_token%3D\
                     [redacted]%26next%3D%252Fhome%252Fpins"
                ),
            ),
            (
                format!(
                    "go?target=https%253A%252F%252Fx.co%252F%253Fauto_login%253D{token}%2526a%253Db"
                ),
                "go?target=https%253A%252F%252Fx.co%252F%253Fauto_login%253D[redacted]%2526a%253Db"
                    .to_owned(),
            ),
            (
                format!("go?target=https%3A%2F%2Fx.com%2Fgo%3Fs%3D{token}%23top"),
                "go?target=https%3A%2F%2Fx.com%2Fgo%3Fs%3D[redacted]%23top".to_owned(),
            ),
        ];
        check(
            &pairs
                .iter()
                .map(|(raw, want)| (raw.as_str(), want.as_str()))
                .collect::<Vec<_>>(),
        );
    }

    #[test]
    fn signed_url_signatures_and_hyphenated_secret_names_are_masked() {
        let hex = "0123456789abcdef".repeat(4);
        let pairs = [
            (
                format!(
                    "https://b.s3.amazonaws.com/f.zip?X-Amz-Algorithm=AWS4-HMAC-SHA256\
                     &X-Amz-Expires=600&X-Amz-Signature={hex}"
                ),
                "https://b.s3.amazonaws.com/f.zip?X-Amz-Algorithm=AWS4-HMAC-SHA256\
                 &X-Amz-Expires=600&X-Amz-Signature=[redacted]"
                    .to_owned(),
            ),
            (
                format!("https://storage.googleapis.com/b/o?X-Goog-Signature={hex}&X-Goog-Date=1"),
                "https://storage.googleapis.com/b/o?X-Goog-Signature=[redacted]&X-Goog-Date=1"
                    .to_owned(),
            ),
            (
                "https://x.co/f?Signature=abc123def&sig=0a1b2c3d".to_owned(),
                "https://x.co/f?Signature=[redacted]&sig=[redacted]".to_owned(),
            ),
            (
                "https://x.co/a?x-api-token=AbC123&x-auth-token=Zz9&api-key=k1&access-token=t2"
                    .to_owned(),
                "https://x.co/a?x-api-token=[redacted]&x-auth-token=[redacted]\
                 &api-key=[redacted]&access-token=[redacted]"
                    .to_owned(),
            ),
            (
                "go?target=https%3A%2F%2Fx.co%2Fa%3Fx-api-token%3DAbC123%26b%3D1".to_owned(),
                "go?target=https%3A%2F%2Fx.co%2Fa%3Fx-api-token%3D[redacted]%26b%3D1".to_owned(),
            ),
        ];
        check(
            &pairs
                .iter()
                .map(|(raw, want)| (raw.as_str(), want.as_str()))
                .collect::<Vec<_>>(),
        );
    }

    /// Long values that look random by length alone but are ids, playlists, searches, paths or
    /// branch names the owner needs, and `#name=value` outside a URL.
    #[test]
    fn owner_needed_link_values_and_plain_text_fragments_are_left_alone() {
        for text in [
            "https://www.google.com/search?q=rust+tokio+spawn+blocking+error+E0277",
            "https://www.youtube.com/playlist?list=PLx9Kq2Lm8Rt4Vz7Yb1Nc5Df3Gh6Jk0Wp",
            "https://drive.google.com/open?id=1AbCdEfGhIjKlMnOpQrStUvWxYz0123456789_-AbCd",
            "https://docs.google.com/a?query=Q4Revenue2026ByRegionAndProductLineSummary",
            "https://x.com/login?next=%2Fdashboard%2Fproject%2F12345%2Fsettings",
            "https://x.com/login?redirect_uri=%2Fapp%2FAbCdEf1234567890GhIjKlMnOp",
            "https://github.com/o/r/pull/123/files?ref=hsr-t35-reliability-followup-2026",
            "https://x.co/p?slug=Fix-CI-Red-2026-12-15-Hub-Slack-Reliability",
            "https://x.co/r?u=https%3A%2F%2Fexample.com%2FAbCdEf1234567890GhIjKl",
            "설정 #key=AbCdEf1234567890GhIjKlMnOpQrSt12 참고",
            "note #token=AbCdEf1234567890 in the doc",
        ] {
            assert_eq!(masked(text), text);
        }
    }

    #[test]
    fn identifiers_paths_and_short_values_in_urls_are_left_alone() {
        for text in [
            "https://www.notion.so/Plan-abc?p=0123456789abcdef0123456789abcdef&pm=s",
            "https://x.com/a?id=123e4567-e89b-12d3-a456-426614174000",
            "https://github.com/o/r/compare?sha=0123456789abcdef0123456789abcdef01234567",
            "https://x.com/login?next=/settings/notifications/channel1234567890abcdef",
            "https://github.com/o/r/blob/main/a.rs#L120-L140",
            "https://x.com/r?target=https%3A%2F%2Fexample.com%2Fdocs%3Fpage%3D2%26lang%3Dko",
            "https://www.youtube.com/watch?v=dQw4w9WgXcQ&t=42s",
            "https://x.com/s?q=release+notes+2026",
            "https://x.com/app#/settings?tab=profile",
        ] {
            assert_eq!(masked(text), text);
        }
    }

    #[test]
    fn phone_numbers_and_owner_literals_are_masked() {
        assert_eq!(masked("연락처 010-1234-5678 로"), "연락처 [redacted] 로");
        assert_eq!(masked("tel 01012345678"), "tel [redacted]");
        assert_eq!(masked("+82 10-1234-5678"), "[redacted]");
        assert_eq!(
            redact_with(
                "배송지 서울시 강남구 테헤란로 1 · 생일 1990-01-02",
                " 서울시 강남구 테헤란로 1 ,1990-01-02,"
            ),
            "배송지 [redacted] · 생일 [redacted]"
        );
    }

    #[test]
    fn ordinary_text_is_left_alone() {
        for text in [
            "PR #3786 merged",
            "2026-12-14 03:06 에 실행",
            "<@U0C9ST69M8B> 확인 부탁",
            "<#C0123456789|general> 코드 리뷰",
            "위시켓 요금 170,000원",
            "인증 수수료 12000원",
            "코드 리뷰 2026년 12월",
            "https://acme.slack.com/archives/C01/p1700000000000001 코드",
            "ts 1700000000.000001 code",
            "비밀번호를 변경하세요",
            "password reset link",
            "build took 1234 ms",
            "v1.2.3 코드 배포",
        ] {
            assert_eq!(masked(text), text);
        }
    }

    #[test]
    fn redaction_is_idempotent() {
        let raw = "Slack 확인 코드 169399, 임시비밀번호 3786349, FERRYX_MACHINE_TOKEN=abc, \
                   https://x.y/?token=t&code=1, 010-1234-5678, Bearer abcdefghijk, Cookie: a=b";
        let once = masked(raw);
        assert!(
            !once.contains("169399") && !once.contains("3786349") && !once.contains("5678"),
            "{once}"
        );
        assert_eq!(masked(&once), once);
    }

    #[test]
    fn slack_bodies_redact_text_fields_only_for_post_methods() {
        let mut body = serde_json::json!({
            "channel": "C1", "ts": "1700000000.000123", "text": "인증번호 123456",
            "blocks": [{"type": "section", "text": {"type": "mrkdwn", "text": "코드 654321"}},
                       {"type": "rich_text", "elements": [{"type": "text", "text": "OTP 9999"}]},
                       {"type": "actions", "elements": [{"type": "button", "value": "code 123456"}]}],
        });
        let mut read = body.clone();
        redact_slack_body("chat.postMessage", &mut body);
        assert_eq!(body["text"], "인증번호 [redacted]");
        assert_eq!(body["blocks"][0]["text"]["text"], "코드 [redacted]");
        assert_eq!(body["blocks"][1]["elements"][0]["text"], "OTP [redacted]");
        assert_eq!(body["blocks"][2]["elements"][0]["value"], "code 123456");
        assert_eq!(body["ts"], "1700000000.000123");
        let mut legacy = serde_json::json!({
            "attachments": [{"fallback": "OTP 482913", "pretext": "코드 482913",
                             "title": "인증번호 482913", "color": "#123456"}],
            "blocks": [{"type": "image", "image_url": "https://x.y/a.png",
                         "alt_text": "보안코드 482913"}],
        });
        redact_slack_body("chat.update", &mut legacy);
        assert!(!legacy.to_string().contains("482913"), "{legacy}");
        assert_eq!(legacy["attachments"][0]["title"], "인증번호 [redacted]");
        assert_eq!(legacy["attachments"][0]["color"], "#123456");
        assert_eq!(legacy["blocks"][0]["alt_text"], "보안코드 [redacted]");
        redact_slack_body("conversations.replies", &mut read);
        assert_eq!(read["text"], "인증번호 123456");
    }

    #[cfg(feature = "hub-slack")]
    mod transport {
        use crate::chat::session::SessionKey;
        use crate::chat::slack_web::mock;

        /// The `text` and `blocks` of every post and edit the mock Slack received.
        fn posted_texts(calls: &mock::Calls) -> Vec<String> {
            calls
                .lock()
                .unwrap()
                .iter()
                .filter(|(method, _)| method == "chat.postMessage" || method == "chat.update")
                .map(|(_, body)| format!("{} {}", body["text"], body["blocks"]))
                .collect()
        }

        fn assert_masked(bodies: &[String]) {
            assert!(!bodies.is_empty());
            let six_digits = regex::Regex::new(r"[0-9]{6}").unwrap();
            for body in bodies {
                eprintln!("captured slack body: {body}");
                assert!(body.contains("[redacted]"), "{body}");
                assert!(!body.contains("483920"), "{body}");
                assert!(!body.contains("sgq3Lap"), "{body}");
                assert!(!six_digits.is_match(body), "{body}");
            }
        }

        #[tokio::test]
        async fn post_json_and_update_send_masked_bodies() {
            let (base, calls) = mock::serve("B1").await;
            crate::chat::slack::with_test_api(base, "xoxb-test".into(), async {
                crate::chat::slack_web::post_message("C1", "인증번호 483920 입력")
                    .await
                    .unwrap();
                crate::chat::slack_web::update_message(
                    "C1",
                    "1700000000.000001",
                    "password: sgq3Lap!v",
                )
                .await
                .unwrap();
            })
            .await;
            assert_masked(&posted_texts(&calls));
        }

        #[tokio::test]
        async fn slack_call_sends_masked_text_and_blocks() {
            let (base, calls) = mock::serve("B1").await;
            crate::chat::slack::with_test_api(base, "xoxb-test".into(), async {
                assert!(crate::chat::slack::call_method("chat.postMessage", serde_json::json!({
                    "channel": "C1", "text": "Slack 확인 코드 483920",
                    "blocks": [{"type": "section", "text": {"type": "mrkdwn", "text": "보안코드 483920"}}],
                })).await.unwrap());
            }).await;
            assert_masked(&posted_texts(&calls));
        }

        #[tokio::test]
        async fn an_outbox_row_is_stored_and_drained_masked() {
            let pool = crate::storage::memory().await.unwrap();
            let session = SessionKey::new("slack", None::<String>, "C1", None::<String>, "owner");
            let (base, calls) = mock::serve("B1").await;
            let posted = crate::chat::slack::with_test_api(
                base,
                "xoxb-test".into(),
                crate::chat::reply::queue_and_post(
                    &pool,
                    &session,
                    "메일: 인증번호 483920 (Atlassian)",
                ),
            )
            .await
            .unwrap();
            assert!(posted.is_some());
            let stored: String = sqlx::query_scalar("SELECT text FROM chat_outbox")
                .fetch_one(&pool)
                .await
                .unwrap();
            eprintln!("stored outbox text: {stored}");
            assert_eq!(stored, "메일: 인증번호 [redacted] (Atlassian)");
            assert_masked(&posted_texts(&calls));
        }

        /// A row written before redaction existed (or by a path that skipped it) is still cut
        /// into masked chunks, and the stored chunk JSON a retry replays holds no raw value.
        #[tokio::test]
        async fn a_raw_stored_row_is_chunked_and_posted_masked() {
            let pool = crate::storage::memory().await.unwrap();
            let session = SessionKey::new("slack", None::<String>, "C1", None::<String>, "owner");
            let key = session.storage_key();
            let raw = "임시 비밀번호가 3786349로 발급되었습니다";
            let id = sqlx::query(
                "INSERT INTO chat_outbox(session_key, platform, text, created_at)
                 VALUES(?, 'slack', ?, ?)",
            )
            .bind(&key)
            .bind(raw)
            .bind(crate::storage::now_rfc3339())
            .execute(&pool)
            .await
            .unwrap()
            .last_insert_rowid();
            let (base, calls) = mock::serve("B1").await;
            let delivered = crate::chat::slack::with_test_api(
                base,
                "xoxb-test".into(),
                crate::chat::reply::deliver_stored(&pool, id, &key, raw),
            )
            .await
            .unwrap();
            assert!(delivered);
            let chunks: String =
                sqlx::query_scalar("SELECT send_chunks_json FROM chat_outbox WHERE id = ?")
                    .bind(id)
                    .fetch_one(&pool)
                    .await
                    .unwrap();
            eprintln!("stored chunk json: {chunks}");
            assert!(
                chunks.contains("[redacted]") && !chunks.contains("3786349"),
                "{chunks}"
            );
            assert_masked(&posted_texts(&calls));
        }
    }
}
