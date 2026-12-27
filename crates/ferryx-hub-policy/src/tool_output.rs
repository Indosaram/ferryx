//! Runs a command-line tool and reads its structured output.
use serde_json::Value;

use crate::error::{HubError, Result};

pub async fn run_json(program: &str, args: &[String]) -> Result<Value> {
    let output = crate::child_env::command(program)
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .output()
        .await
        .map_err(|error| HubError::message(format!("{program} could not start: {error}")))?;
    if !output.status.success() {
        let stderr: String = String::from_utf8_lossy(&output.stderr)
            .chars()
            .take(500)
            .collect();
        return Err(HubError::message(format!(
            "{program} exited {}: {stderr}",
            output.status
        )));
    }
    decode_structured_output(&output.stdout, program)
}

/// Decodes a CLI's stdout the way omo did: empty output is an empty list, then one JSON
/// document, then NDJSON (`imsg ... --json` prints one object per line), then YAML (a CLI's
/// list` prints YAML with `items`/`next_page`/`summary`). Only the parser error is reported,
/// never the output itself, because it holds private message content.
pub fn decode_structured_output(bytes: &[u8], program: &str) -> Result<Value> {
    if bytes.iter().all(u8::is_ascii_whitespace) {
        return Ok(Value::Array(Vec::new()));
    }
    let json_error = match serde_json::from_slice::<Value>(bytes) {
        Ok(value) => return Ok(value),
        Err(error) => error,
    };
    let text = String::from_utf8_lossy(bytes);
    let lines: Option<Vec<Value>> = text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(|line| serde_json::from_str::<Value>(line).ok())
        .collect();
    if let Some(items) = lines.filter(|items| !items.is_empty()) {
        return Ok(Value::Array(items));
    }
    // Only a document that starts like YAML (`key:` or `- item`) counts: a prose error such
    // as "authorization denied (code: 23)" also parses as a one-entry YAML mapping.
    let first = text
        .lines()
        .map(str::trim_end)
        .find(|line| !line.trim().is_empty());
    let looks_like_yaml = first.is_some_and(|line| {
        line.starts_with("- ")
            || line == "-"
            || line.split_once(':').is_some_and(|(key, rest)| {
                !key.is_empty()
                    && key
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
                    && (rest.is_empty() || rest.starts_with(' '))
            })
    });
    match looks_like_yaml
        .then(|| serde_yaml::from_slice::<Value>(bytes))
        .and_then(std::result::Result::ok)
    {
        Some(value @ (Value::Object(_) | Value::Array(_))) => Ok(value),
        _ => Err(HubError::message(format!(
            "{program} returned invalid structured output (not JSON, NDJSON or a YAML document): {json_error}"
        ))),
    }
}

pub fn is_auth_failure(output_tail: &str) -> bool {
    let lower = output_tail.to_ascii_lowercase();
    [
        "auth_expired",
        "invalid_grant",
        "unauthorized",
        "not logged in",
        "invalid credentials",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}
