//! Unified domain types, errors, redaction helpers, and provider trait for multi-provider issue
//! tracker intake (GitHub, Linear, GitLab, Jira).

use std::fmt;
use std::str::FromStr;
use std::sync::LazyLock;

use async_trait::async_trait;
use ferryx_foundation::ipc_error::{IpcError, IpcErrorCode};
use regex::{Captures, Regex};
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Ceiling on issue body text returned in desktop previews.
pub const TRACKER_ISSUE_BODY_MAX_BYTES: usize = 16 * 1024;
/// Ceiling on issue title length.
pub const TRACKER_ISSUE_TITLE_MAX_CHARS: usize = 300;
/// Ceiling on error bodies surfaced to callers.
const ERROR_BODY_MAX_BYTES: usize = 512;

/// Supported external issue tracker providers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TrackerKind {
    #[serde(alias = "gh")]
    GitHub,
    #[serde(alias = "lin")]
    Linear,
    #[serde(alias = "gl")]
    GitLab,
    Jira,
}

impl TrackerKind {
    /// Canonical lowercase wire name (`"github"`, `"linear"`, `"gitlab"`, `"jira"`).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::GitHub => "github",
            Self::Linear => "linear",
            Self::GitLab => "gitlab",
            Self::Jira => "jira",
        }
    }

    /// Human-readable display label.
    #[must_use]
    pub const fn display_name(self) -> &'static str {
        match self {
            Self::GitHub => "GitHub",
            Self::Linear => "Linear",
            Self::GitLab => "GitLab",
            Self::Jira => "Jira",
        }
    }

    /// Short branch-slug prefix used when suggesting worktree branch slugs.
    #[must_use]
    pub const fn slug_prefix(self) -> &'static str {
        match self {
            Self::GitHub => "gh",
            Self::Linear => "lin",
            Self::GitLab => "gl",
            Self::Jira => "jira",
        }
    }

    /// Default API base URL when the connection does not override it.
    #[must_use]
    pub const fn default_base_url(self) -> Option<&'static str> {
        match self {
            Self::GitHub => Some("https://api.github.com"),
            Self::Linear => Some("https://api.linear.app/graphql"),
            Self::GitLab => Some("https://gitlab.com"),
            Self::Jira => None,
        }
    }
}

impl fmt::Display for TrackerKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for TrackerKind {
    type Err = TrackerError;

    fn from_str(raw: &str) -> Result<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "github" | "gh" => Ok(Self::GitHub),
            "linear" | "lin" => Ok(Self::Linear),
            "gitlab" | "gl" => Ok(Self::GitLab),
            "jira" => Ok(Self::Jira),
            other => Err(TrackerError::Invalid(format!(
                "unsupported issue tracker provider `{other}`; expected github, linear, gitlab, or jira"
            ))),
        }
    }
}

/// Normalized issue returned by every [`IssueTrackerProvider`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TrackerIssue {
    pub provider: TrackerKind,
    pub id: String,
    pub key: String,
    pub title: String,
    pub body: String,
    pub url: String,
    pub state: String,
    #[serde(default)]
    pub labels: Vec<String>,
    #[serde(default)]
    pub assignee: Option<String>,
    pub suggested_branch_slug: String,
}

/// Optional filters passed to [`IssueTrackerProvider::list_issues`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ListIssuesFilter {
    #[serde(default)]
    pub state: Option<String>,
    #[serde(default)]
    pub query: Option<String>,
    #[serde(default)]
    pub project: Option<String>,
    #[serde(default)]
    pub team: Option<String>,
    #[serde(default)]
    pub limit: Option<usize>,
}

impl ListIssuesFilter {
    /// Clamped page limit in `1..=100` (default 25).
    #[must_use]
    pub fn effective_limit(&self) -> usize {
        self.limit.unwrap_or(25).clamp(1, 100)
    }
}

/// Fields used to create a new issue via [`IssueTrackerProvider::create_issue`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateIssueInput {
    pub title: String,
    #[serde(default)]
    pub body: String,
    #[serde(default)]
    pub labels: Vec<String>,
    #[serde(default)]
    pub project: Option<String>,
    #[serde(default)]
    pub team: Option<String>,
    #[serde(default)]
    pub issue_type: Option<String>,
}

/// Unified asynchronous issue tracker provider contract.
#[async_trait]
pub trait IssueTrackerProvider: Send + Sync {
    fn kind(&self) -> TrackerKind;
    async fn list_issues(&self, filter: &ListIssuesFilter) -> Result<Vec<TrackerIssue>>;
    async fn get_issue(&self, issue_ref: &str) -> Result<TrackerIssue>;
    async fn create_issue(&self, input: &CreateIssueInput) -> Result<TrackerIssue>;
}

/// Errors produced by tracker configuration, credential resolution, or remote API calls.
/// Every string payload is redacted before construction so secrets never escape into logs or UI.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum TrackerError {
    #[error("invalid tracker request: {0}")]
    Invalid(String),
    #[error("tracker authentication failed: {0}")]
    Unauthorized(String),
    #[error("tracker issue not found: {0}")]
    NotFound(String),
    #[error("tracker rate limit reached: {0}")]
    RateLimited(String),
    #[error("tracker HTTP {status}: {body}")]
    Http { status: u16, body: String },
    #[error("failed to parse tracker response: {0}")]
    Parse(String),
    #[error("tracker unavailable: {0}")]
    Unavailable(String),
    #[error("tracker credential error: {0}")]
    Secret(String),
    #[error("tracker I/O error: {0}")]
    Io(String),
}

pub type Result<T> = std::result::Result<T, TrackerError>;

impl TrackerError {
    /// Converts a tracker failure into a structured desktop IPC error.
    #[must_use]
    pub fn to_ipc_error(&self) -> IpcError {
        let code = match self {
            Self::Invalid(_) => IpcErrorCode::InvalidArgument,
            Self::Unauthorized(_) | Self::Secret(_) => IpcErrorCode::Unauthorized,
            Self::NotFound(_) => IpcErrorCode::NotFound,
            Self::RateLimited(_) => IpcErrorCode::RateLimited,
            Self::Parse(_) => IpcErrorCode::ParseError,
            Self::Unavailable(_) => IpcErrorCode::Unsupported,
            Self::Http {
                status: 401 | 403, ..
            } => IpcErrorCode::Unauthorized,
            Self::Http { status: 404, .. } => IpcErrorCode::NotFound,
            Self::Http { status: 429, .. } => IpcErrorCode::RateLimited,
            Self::Http { .. } => IpcErrorCode::InternalError,
            Self::Io(_) => IpcErrorCode::IoError,
        };
        IpcError::new(code, self.to_string())
    }
}

/// Drops control characters (keeping newlines and tabs) so issue text stays inert in UI previews
/// and cannot carry terminal escape sequences.
#[must_use]
pub fn sanitize_issue_text(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut chars = value.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\r' => {
                if chars.peek() != Some(&'\n') {
                    out.push('\n');
                }
            }
            '\n' | '\t' => out.push(ch),
            ch if ch.is_control() => {}
            ch => out.push(ch),
        }
    }
    out
}

/// Bounds text to `max_chars` Unicode scalar values.
#[must_use]
pub fn bound_chars(value: &str, max_chars: usize) -> String {
    if value.chars().count() <= max_chars {
        return value.to_owned();
    }
    value.chars().take(max_chars).collect()
}

/// Bounds text to `max_bytes` UTF-8 bytes on a character boundary, reporting whether truncation
/// occurred.
#[must_use]
pub fn bound_bytes(value: &str, max_bytes: usize) -> (String, bool) {
    if value.len() <= max_bytes {
        return (value.to_owned(), false);
    }
    let mut end = max_bytes;
    while end > 0 && !value.is_char_boundary(end) {
        end -= 1;
    }
    (value[..end].to_owned(), true)
}

static TRACKER_TOKENS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"lin_api_[A-Za-z0-9_-]{6,}",
        r"|ATATT3x[A-Za-z0-9_=+-]{6,}",
        r"|glpat-[A-Za-z0-9_-]{6,}",
        r"|gh[pousr]_[A-Za-z0-9]{6,}",
        r"|github_pat_[A-Za-z0-9_]{6,}",
    ))
    .expect("tracker token regex compiles")
});

static BASIC_AUTH: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(basic[ \t]+)[A-Za-z0-9+/=]{6,}").expect("basic auth regex compiles")
});

static PRIVATE_TOKEN_HEADER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(private-token[ \t]*[:=][ \t]*)[^\s,;]+")
        .expect("private-token header regex compiles")
});

static AUTH_HEADER_RAW: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(authorization[ \t]*[:=][ \t]*)([^\r\n,;]+)")
        .expect("authorization header regex compiles")
});

/// Redacts known secret values plus tracker token patterns (`lin_api_*`, `glpat-*`, `ATATT3x*`,
/// `ghp_*`, `Bearer ...`, `Basic ...`, `PRIVATE-TOKEN: ...`, URL userinfo, etc.) from error text.
#[must_use]
pub fn redact_secrets(text: &str, known_secrets: &[&str]) -> String {
    let mut out = text.to_owned();
    for secret in known_secrets {
        let trimmed = secret.trim();
        if trimmed.len() >= 4 {
            out = out.replace(trimmed, "[redacted]");
        }
    }
    out = crate::outbound_redact::redact(&out);
    out = TRACKER_TOKENS.replace_all(&out, "[redacted]").into_owned();
    out = BASIC_AUTH
        .replace_all(&out, |caps: &Captures| format!("{}[redacted]", &caps[1]))
        .into_owned();
    out = PRIVATE_TOKEN_HEADER
        .replace_all(&out, |caps: &Captures| format!("{}[redacted]", &caps[1]))
        .into_owned();
    out = AUTH_HEADER_RAW
        .replace_all(&out, |caps: &Captures| {
            let value = caps[2].trim();
            if value == "[redacted]"
                || value.eq_ignore_ascii_case("bearer [redacted]")
                || value.eq_ignore_ascii_case("basic [redacted]")
            {
                caps[0].to_owned()
            } else {
                format!("{}[redacted]", &caps[1])
            }
        })
        .into_owned();
    out
}

/// Redacts and bounds an HTTP error response body for inclusion in [`TrackerError`].
#[must_use]
pub fn short_redacted_body(body: &[u8], known_secrets: &[&str]) -> String {
    let raw = String::from_utf8_lossy(body);
    let sanitized = sanitize_issue_text(raw.trim());
    let redacted = redact_secrets(&sanitized, known_secrets);
    let (bounded, truncated) = bound_bytes(&redacted, ERROR_BODY_MAX_BYTES);
    if truncated {
        format!("{bounded}...")
    } else {
        bounded
    }
}

/// Maps common HTTP error status codes onto structured [`TrackerError`] variants while redacting
/// all secret material from the response body.
#[must_use]
pub fn classify_http_error(
    provider: TrackerKind,
    status: u16,
    body: &[u8],
    known_secrets: &[&str],
) -> TrackerError {
    let detail = short_redacted_body(body, known_secrets);
    match status {
        401 | 403 => TrackerError::Unauthorized(format!(
            "{} rejected credentials (HTTP {status}): {}",
            provider.display_name(),
            if detail.is_empty() {
                "check your vault item or tracker secret".to_owned()
            } else {
                detail
            }
        )),
        404 => TrackerError::NotFound(format!(
            "{} issue or project was not found (HTTP 404)",
            provider.display_name()
        )),
        429 => TrackerError::RateLimited(format!(
            "{} rate limit exceeded (HTTP 429)",
            provider.display_name()
        )),
        _ => TrackerError::Http {
            status,
            body: detail,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tracker_kind_parses_canonical_names_and_aliases() {
        assert_eq!(
            "github".parse::<TrackerKind>().unwrap(),
            TrackerKind::GitHub
        );
        assert_eq!(
            "GitHub".parse::<TrackerKind>().unwrap(),
            TrackerKind::GitHub
        );
        assert_eq!(
            "linear".parse::<TrackerKind>().unwrap(),
            TrackerKind::Linear
        );
        assert_eq!(
            "gitlab".parse::<TrackerKind>().unwrap(),
            TrackerKind::GitLab
        );
        assert_eq!("jira".parse::<TrackerKind>().unwrap(), TrackerKind::Jira);
        assert!("unknown".parse::<TrackerKind>().is_err());
    }

    #[test]
    fn redact_secrets_scrubs_known_literals_and_provider_token_formats() {
        let secret = "super-secret-value-999";
        let lin_tok = concat!("lin_api_", "abcdef1234567890");
        let gl_tok = concat!("glpat-", "xyz987654321");
        let jira_tok = concat!("ATATT3x", "FfGF0secretToken999");
        let sample = format!(
            "failed with {secret}, {lin_tok}, {gl_tok}, \
             {jira_tok}, Basic dXNlcjpwYXNzMTIz, PRIVATE-TOKEN: mytok123456, \
             Authorization: raw-custom-header-secret"
        );
        let scrubbed = redact_secrets(&sample, &[secret]);
        for leaked in [
            secret,
            lin_tok,
            gl_tok,
            jira_tok,
            "dXNlcjpwYXNzMTIz",
            "mytok123456",
            "raw-custom-header-secret",
        ] {
            assert!(
                !scrubbed.contains(leaked),
                "leaked `{leaked}` in `{scrubbed}`"
            );
        }
        assert!(scrubbed.contains("[redacted]"));
        // Redacting already-redacted output is idempotent.
        assert_eq!(redact_secrets(&scrubbed, &[secret]), scrubbed);
    }

    #[test]
    fn sanitize_issue_text_strips_escape_codes_but_keeps_newlines() {
        let raw = "Title \x1b[31mred\x1b[0m\r\nLine 2\tindented\x07";
        assert_eq!(
            sanitize_issue_text(raw),
            "Title [31mred[0m\nLine 2\tindented"
        );
    }
}
