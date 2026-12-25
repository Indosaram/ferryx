//! Gateway tools the agent and the action loop call.
//! Browser drives Camofox through the Chrome CDP port, the same client omo uses.
use std::collections::HashSet;
use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sqlx::SqlitePool;

use crate::effect::{classify_command, requires_always_ask, Effect};
use crate::error::{HubError, Result};

pub const NAMES: &[&str] = &[
    "browser",
    "browser.eval",
    "browser.navigate",
    "browser.screenshot",
    "browser.snapshot",
    "browser.upload",
    "cron",
    "file",
    "mcp",
    "memory",
    "message_context",
    "skills",
    "terminal",
    "web",
];

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("duplicate tool name: {0}")]
pub struct DuplicateToolError(pub String);

/// Validates that all tool names in `names` are unique, returning them in order or rejecting the
/// first duplicate.
pub fn validate_unique_tool_names<I, S>(
    names: I,
) -> std::result::Result<Vec<String>, DuplicateToolError>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut seen = HashSet::new();
    let mut unique = Vec::new();
    for name in names {
        let name = name.as_ref().to_owned();
        if !seen.insert(name.clone()) {
            return Err(DuplicateToolError(name));
        }
        unique.push(name);
    }
    Ok(unique)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolErrorResult {
    pub ok: bool,
    pub code: String,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user_message: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub action: Option<crate::supervisor::request::ErrorAction>,
}

impl ToolErrorResult {
    pub fn from_hub_error(err: &HubError) -> Self {
        let code = if let Some(code) = err.code() {
            code.to_owned()
        } else {
            match err {
                HubError::BrowserRejected { code, .. } | HubError::SlackRejected { code, .. } => {
                    code.clone()
                }
                HubError::Config(_) => "CONFIG_ERROR".to_owned(),
                HubError::Sql(_) | HubError::Migrate(_) => "STORAGE".to_owned(),
                HubError::Io(_) => "IO_ERROR".to_owned(),
                _ => "TOOL_ERROR".to_owned(),
            }
        };
        Self {
            ok: false,
            code,
            message: err.to_string(),
            user_message: None,
            action: None,
        }
    }
}

/// Formats a [`HubError`] as a uniform [`ToolErrorResult`] JSON object.
pub fn tool_error_json(err: &crate::error::HubError) -> Value {
    serde_json::to_value(ToolErrorResult::from_hub_error(err)).unwrap_or_else(|_| {
        json!({
            "ok": false,
            "code": "TOOL_ERROR",
            "message": err.to_string(),
        })
    })
}

/// Runs [`dispatch`] and normalizes any tool failure into a uniform [`ToolErrorResult`] JSON
/// envelope.
pub async fn dispatch_safe(pool: &SqlitePool, name: &str, args: &Value, approved: bool) -> Value {
    match dispatch(pool, name, args, approved).await {
        Ok(value) => value,
        Err(err) => tool_error_json(&err),
    }
}

/// Runs one tool. `approved` is the owner's ledger decision for a side effect.
pub async fn dispatch(
    pool: &SqlitePool,
    name: &str,
    args: &Value,
    approved: bool,
) -> Result<Value> {
    match name {
        "terminal" => {
            let command = required_str(args, "command")?;
            let effect = classify_command(command, None).effect;
            let rule =
                crate::supervisor::autonomy_rules::decide_command(pool, "", command, effect, false)
                    .await?;
            if rule == crate::supervisor::autonomy_rules::Decision::Deny {
                return Err(HubError::message(
                    "an owner autonomy rule denies this command",
                ));
            }
            let output = run_allowed(command, approved).await?;
            Ok(json!({"output": output}))
        }
        "file" => file_op(args, approved).await,
        "web" => web_get(args).await,
        "memory" => memory_op(pool, args).await,
        "message_context" => message_context(args).await,
        "cron" => cron_list(pool).await,
        "skills" => Ok(json!({"skills": list_skills(skills_root(args))})),
        "mcp" => mcp_list(pool).await,
        "browser" => crate::browser::execute(args).await,
        "browser.navigate" => browser_action("navigate", args).await,
        "browser.snapshot" => browser_action("snapshot", args).await,
        "browser.eval" => browser_action("eval", args).await,
        "browser.screenshot" => browser_action("screenshot", args).await,
        "browser.upload" => browser_action("upload", args).await,
        other => Err(HubError::message(format!("unknown gateway tool: {other}"))),
    }
}

/// Delegates a dot-separated `browser.<action>` tool call to [`crate::browser_bridge`].
pub(crate) async fn browser_action(action: &str, args: &Value) -> Result<Value> {
    let mut payload = match args {
        Value::Object(map) => map.clone(),
        Value::Null => serde_json::Map::new(),
        _ => {
            return Err(HubError::message(format!(
                "browser.{action} arguments must be a JSON object"
            )));
        }
    };
    payload.insert("action".to_owned(), Value::String(action.to_owned()));
    crate::browser_bridge::execute(&Value::Object(payload)).await
}

pub async fn run_allowed(command: &str, approved: bool) -> Result<String> {
    let class = classify_command(command, None);
    if !approved && (requires_always_ask(class.effect, false) || !effect_may_run(class.effect)) {
        return Err(HubError::message(format!(
            "effect {} needs owner approval before it runs",
            class.effect.as_str()
        )));
    }
    run_command(command).await
}

fn effect_may_run(effect: Effect) -> bool {
    matches!(effect, Effect::Read | Effect::Draft)
}

pub async fn run_command(command: &str) -> Result<String> {
    let output = tokio::time::timeout(
        std::time::Duration::from_secs(30),
        crate::child_env::command("sh")
            .arg("-c")
            .arg(command)
            .output(),
    )
    .await
    .map_err(|_| HubError::message("tool command timed out"))?
    .map_err(|error| HubError::message(error.to_string()))?;
    if !output.status.success() {
        return Err(HubError::message(format!(
            "tool command failed: {}",
            String::from_utf8_lossy(&output.stderr)
        )));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

async fn file_op(args: &Value, approved: bool) -> Result<Value> {
    let path = required_str(args, "path")?;
    if args.get("content").is_some() {
        if !approved && !crate::effect::is_draft_path(path, None) {
            return Err(HubError::message(
                "writing outside a draft path needs owner approval",
            ));
        }
        let content = required_str(args, "content")?;
        if let Some(parent) = Path::new(path).parent() {
            if !parent.as_os_str().is_empty() {
                tokio::fs::create_dir_all(parent)
                    .await
                    .map_err(|error| HubError::message(error.to_string()))?;
            }
        }
        tokio::fs::write(path, content)
            .await
            .map_err(|error| HubError::message(error.to_string()))?;
        return Ok(json!({"wrote": path}));
    }
    let text = tokio::fs::read_to_string(path)
        .await
        .map_err(|error| HubError::message(error.to_string()))?;
    Ok(json!({"content": text}))
}

async fn web_get(args: &Value) -> Result<Value> {
    let url = required_str(args, "url")?;
    #[cfg(any(
        feature = "hub-slack",
        feature = "hub-discord",
        feature = "hub-voice",
        feature = "hub-telegram",
        feature = "hub-mcp-client"
    ))]
    {
        let client = crate::ssrf::build_ssrf_safe_client(std::time::Duration::from_secs(15))
            .map_err(|error| HubError::message(error.to_string()))?;
        let req = client
            .get(url)
            .build()
            .map_err(|error| HubError::message(error.to_string()))?;
        let response = crate::ssrf::fetch_with_ssrf_redirects(&client, req, 1_048_576)
            .await
            .map_err(|error| HubError::message(error.to_string()))?;
        let body = String::from_utf8_lossy(&response.body);
        let clipped: String = body.chars().take(4000).collect();
        Ok(json!({
            "status": response.status,
            "body": clipped,
            "finalUrl": response.final_url,
        }))
    }
    #[cfg(not(any(
        feature = "hub-slack",
        feature = "hub-discord",
        feature = "hub-voice",
        feature = "hub-telegram",
        feature = "hub-mcp-client"
    )))]
    {
        let _ = url;
        Err(HubError::message(
            "web tool needs hub-slack, hub-discord, hub-voice, hub-telegram, or hub-mcp-client",
        ))
    }
}

async fn memory_op(pool: &SqlitePool, args: &Value) -> Result<Value> {
    let store = crate::memory::MemoryStore::new(pool.clone());
    let session = args
        .get("session_key")
        .and_then(Value::as_str)
        .unwrap_or("meta");
    if let Some(content) = args.get("content").and_then(Value::as_str) {
        let memory = store
            .remember(
                session,
                content,
                args.get("metadata").cloned().unwrap_or(json!({})),
            )
            .await?;
        return Ok(json!({"id": memory.id}));
    }
    let query = required_str(args, "query")?;
    let found = store.search(session, query, 5).await?;
    Ok(
        json!({"memories": found.into_iter().map(|item| json!({"content": item.content, "score": item.score})).collect::<Vec<_>>()}),
    )
}

async fn cron_list(pool: &SqlitePool) -> Result<Value> {
    let rows: Vec<(String, String)> =
        sqlx::query_as("SELECT id, expression FROM scheduled_jobs WHERE enabled = 1 ORDER BY id")
            .fetch_all(pool)
            .await?;
    Ok(
        json!({"jobs": rows.into_iter().map(|(id, expression)| json!({"id": id, "expression": expression})).collect::<Vec<_>>()}),
    )
}

async fn message_context(args: &Value) -> Result<Value> {
    if args.get("pages").is_some() {
        return Ok(json!({"messages": crate::context::walk_pages(args)}));
    }
    let channel = args.get("channel").and_then(Value::as_str);
    let ts = args
        .get("ts")
        .or_else(|| args.get("thread_ts"))
        .and_then(Value::as_str);
    if let (Some(channel), Some(ts)) = (channel, ts) {
        let token = args
            .get("token")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .or_else(|| crate::config::secret_from_env("SLACK_BOT_TOKEN"));
        let Some(token) = token.filter(|token| !token.is_empty()) else {
            return Err(HubError::message(
                "message_context needs SLACK_BOT_TOKEN to call conversations.replies",
            ));
        };
        let base = args
            .get("base")
            .and_then(Value::as_str)
            .unwrap_or("https://slack.com/api");
        let messages = crate::context::conversations_replies(base, &token, channel, ts).await?;
        return Ok(json!({"messages": messages}));
    }
    Ok(json!({"messages": crate::context::walk_pages(args)}))
}

async fn mcp_list(pool: &SqlitePool) -> Result<Value> {
    let _ = pool;
    let listed = crate::mcp::tool_list();
    let tools: Vec<&str> = listed
        .iter()
        .filter_map(|tool| tool.get("name").and_then(Value::as_str))
        .collect();
    Ok(json!({"tools": tools}))
}

pub(crate) fn skills_root(args: &Value) -> Option<std::path::PathBuf> {
    args.get("root")
        .and_then(Value::as_str)
        .map(std::path::PathBuf::from)
        .or_else(|| {
            crate::hub_env::var_os("HERMES_HOME")
                .map(|root| std::path::PathBuf::from(root).join("skills"))
        })
        .or_else(|| {
            crate::hub_env::var_os("HOME").map(|home| {
                std::path::PathBuf::from(home)
                    .join(".hermes")
                    .join("skills")
            })
        })
}

pub(crate) fn list_skills(root: Option<std::path::PathBuf>) -> Vec<String> {
    let Some(root) = root else {
        return Vec::new();
    };
    let Ok(entries) = std::fs::read_dir(root) else {
        return Vec::new();
    };
    let mut names = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) == Some("md") {
            if let Some(name) = path.file_stem().and_then(|stem| stem.to_str()) {
                names.push(name.to_owned());
            }
        } else if path.join("SKILL.md").is_file() {
            if let Some(name) = path.file_name().and_then(|name| name.to_str()) {
                names.push(name.to_owned());
            }
        }
    }
    names.sort();
    names
}

fn required_str<'a>(args: &'a Value, key: &str) -> Result<&'a str> {
    args.get(key)
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| HubError::message(format!("tool argument {key} is required")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_read_runs_and_a_spend_waits_for_approval() {
        let pool = crate::storage::memory().await.unwrap();
        let ran = dispatch(&pool, "terminal", &json!({"command": "printf hi"}), false)
            .await
            .unwrap();
        assert_eq!(ran["output"], "hi");
        let held = dispatch(
            &pool,
            "terminal",
            &json!({"command": "stripe charges create --amount 1000"}),
            false,
        )
        .await;
        assert!(held.is_err());
        assert!(NAMES.contains(&"message_context"));
    }

    #[tokio::test]
    async fn memory_and_cron_tools_read_the_hub_database() {
        let pool = crate::storage::memory().await.unwrap();
        dispatch(
            &pool,
            "memory",
            &json!({"session_key": "s", "content": "lane deploy note"}),
            true,
        )
        .await
        .unwrap();
        let found = dispatch(
            &pool,
            "memory",
            &json!({"session_key": "s", "query": "deploy"}),
            true,
        )
        .await
        .unwrap();
        assert_eq!(found["memories"][0]["content"], "lane deploy note");
        sqlx::query("INSERT INTO scheduled_jobs(id, expression, payload_json) VALUES('daily','every 1d','{}')")
            .execute(&pool)
            .await
            .unwrap();
        let jobs = dispatch(&pool, "cron", &json!({}), true).await.unwrap();
        assert_eq!(jobs["jobs"][0]["id"], "daily");
        let mcp = dispatch(&pool, "mcp", &json!({}), true).await.unwrap();
        let mcp_tools = mcp["tools"].as_array().unwrap();
        assert!(mcp_tools.iter().any(|name| name == "agents.list"));
        for tool in [
            "browser.navigate",
            "browser.snapshot",
            "browser.eval",
            "browser.screenshot",
            "browser.upload",
        ] {
            assert!(NAMES.contains(&tool), "{tool} missing from NAMES");
            assert!(
                mcp_tools.iter().any(|name| name == tool),
                "{tool} missing from mcp tools list"
            );
        }
    }

    #[test]
    fn names_includes_memory_and_validates_unique_tool_names() {
        assert!(NAMES.contains(&"memory"));
        let validated = validate_unique_tool_names(NAMES).unwrap();
        assert_eq!(validated.len(), NAMES.len());
        let dup = validate_unique_tool_names(["alpha", "beta", "alpha"]).unwrap_err();
        assert_eq!(dup, DuplicateToolError("alpha".to_owned()));
        assert_eq!(dup.to_string(), "duplicate tool name: alpha");
    }

    #[tokio::test]
    async fn tool_error_result_and_dispatch_safe_normalize_failures() {
        let err = ToolErrorResult {
            ok: false,
            code: "INVALID_REQUEST".into(),
            message: "bad args".into(),
            user_message: Some("Please check your input.".into()),
            action: Some(crate::supervisor::request::ErrorAction::OpenSettings {
                section: "mcp".into(),
                label: "Open settings".into(),
            }),
        };
        let encoded = serde_json::to_value(&err).unwrap();
        assert_eq!(
            encoded,
            json!({
                "ok": false,
                "code": "INVALID_REQUEST",
                "message": "bad args",
                "userMessage": "Please check your input.",
                "action": {
                    "kind": "openSettings",
                    "section": "mcp",
                    "label": "Open settings",
                },
            })
        );
        let decoded: ToolErrorResult = serde_json::from_value(encoded).unwrap();
        assert_eq!(decoded, err);

        let typed = tool_error_json(&HubError::MemoryTooLarge("exceeds limit".into()));
        assert_eq!(typed["ok"], false);
        assert_eq!(typed["code"], "MEMORY_TOO_LARGE");
        assert!(typed.get("userMessage").is_none());
        assert!(typed.get("action").is_none());

        let pool = crate::storage::memory().await.unwrap();
        let failed = dispatch_safe(&pool, "no_such_tool", &json!({}), false).await;
        assert_eq!(failed["ok"], false);
        assert_eq!(failed["code"], "TOOL_ERROR");
        assert!(failed["message"]
            .as_str()
            .unwrap()
            .contains("unknown gateway tool"));

        let ok = dispatch_safe(&pool, "terminal", &json!({"command": "printf ok"}), false).await;
        assert_eq!(ok["output"], "ok");
    }
}
