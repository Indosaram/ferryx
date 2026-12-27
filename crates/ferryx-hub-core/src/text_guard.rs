//! Pure secret-detection, live-endpoint test guards, and shared constants lifted into core.
use std::sync::LazyLock;

use regex::Regex;

use crate::error::{HubError, Result};

pub const CRON_LLM_BIN_ENV: &str = "FERRYX_CRON_LLM_BIN";
pub const CRON_ASIDE_BIN_ENV: &str = "FERRYX_CRON_ASIDE_BIN";

pub use ferryx_hub_proto::sync::MEMORY_CONTENT_MAX_BYTES;
pub const MEMORY_TOO_LARGE: &str = "MEMORY_TOO_LARGE";
/// Refusal code of a send the caller could not confirm (no in-process observer, e.g. the
/// standalone `ferryx-cli mcp`). Nothing was typed.
pub const OBSERVER_UNAVAILABLE: &str = "OBSERVER_UNAVAILABLE";

const SECRET_PREFIXES: [&str; 10] = [
    "sk-",
    "ghp_",
    "github_pat_",
    "xox",
    "AKIA",
    "xapp-",
    "sk_live_",
    "glpat-",
    "AIza",
    "eyJ",
];

static SECRET_SHAPE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?i)(secret|token|passw|api[_-]?key)\w*\s*["']?\s*[=:]|\bbearer\s+\S{8,}"#)
        .unwrap()
});

/// Whether `text` holds something shaped like a credential (`SECRET_PREFIXES`, `SECRET_SHAPE`,
/// or a PEM block).
pub fn looks_like_secret(text: &str) -> bool {
    text.contains("-----BEGIN")
        || SECRET_SHAPE.is_match(text)
        || text
            .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '-'))
            .any(|token| {
                SECRET_PREFIXES
                    .iter()
                    .any(|prefix| token.starts_with(prefix))
            })
}

pub fn refuse_live_endpoint(url: &str) -> Result<()> {
    const LIVE_CHAT_HOSTS: [&str; 3] = ["slack.com", "discord.com", "api.telegram.org"];
    if !cfg!(any(test, feature = "test-support")) {
        return Ok(());
    }
    let rest = url.split_once("://").map_or(url, |(_, rest)| rest);
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host = authority.rsplit('@').next().unwrap_or("");
    let host = host.rsplit_once(':').map_or(host, |(name, port)| {
        if port.chars().all(|c| c.is_ascii_digit()) {
            name
        } else {
            host
        }
    });
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    if LIVE_CHAT_HOSTS
        .iter()
        .any(|live| host == *live || host.ends_with(&format!(".{live}")))
    {
        return Err(HubError::message(format!("live endpoint in test: {host}")));
    }
    Ok(())
}

pub fn normalize_slack_home(raw: &str) -> Option<String> {
    let channel = raw
        .split(',')
        .map(str::trim)
        .find(|part| !part.is_empty())?
        .trim_start_matches('#')
        .trim()
        .to_owned();
    (!channel.is_empty()).then_some(channel)
}
