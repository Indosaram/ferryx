//! Config-file format parsing, ownership matching, merging, and removal for MCP registration.
//!
//! Pure text transformations with no filesystem I/O. Every format preserves all sibling servers
//! (such as `mahord`) and unrelated user settings, and recognizes an existing `ferryx-vault`
//! entry as Ferryx-owned only when it matches the exact Ferryx shape (with any Ferryx CLI
//! executable path, so staged-generation upgrades stay recognized).

use serde_json::{Map as JsonMap, Value as JsonValue};

use super::{MCP_ARGS, MCP_SERVER_NAME};

/// Serialization layout used by an agent's MCP configuration file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ConfigFormat {
    /// JSON object with `"mcpServers": { "<name>": { "command": ..., "args": [...] } }` (Claude, mhc).
    McpServersJson,
    /// TOML document with `[mcp_servers.<name>]` `command = "..."` `args = [...]` (Codex).
    CodexToml,
    /// JSON object with `"mcp": { "<name>": { "type": "local", "command": [...], "enabled": true } }` (OpenCode).
    OpenCodeJson,
}

/// Ownership classification of the `ferryx-vault` entry inside a parsed config document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum EntryStatus {
    Absent,
    FerryxOwned { cli_path: String },
    UserModified,
}

/// Returns `true` when `executable` points to a Ferryx CLI binary (by basename, across separators).
pub(crate) fn is_ferryx_cli_executable(executable: &str) -> bool {
    let trimmed = executable.trim();
    let Some(name) = (!trimmed.is_empty()).then(|| trimmed.rsplit(['/', '\\']).next()).flatten() else {
        return false;
    };
    matches!(name, "ferryx-cli" | "ferryx-cli.exe" | "ferryx" | "ferryx.exe")
}

/// Parses `raw` according to `format` and classifies the `ferryx-vault` entry, if any.
pub(crate) fn inspect_text(format: ConfigFormat, raw: &str) -> Result<EntryStatus, String> {
    let text = strip_utf8_bom(raw);
    match format {
        ConfigFormat::McpServersJson => inspect_json_section(text, "mcpServers", classify_mcp_servers_entry),
        ConfigFormat::OpenCodeJson => inspect_json_section(text, "mcp", classify_opencode_entry),
        ConfigFormat::CodexToml => inspect_codex_toml(text),
    }
}

/// Parses `raw` (or an empty document when `None`), merges the Ferryx-owned `ferryx-vault` entry
/// with `cli_path`, and returns the formatted config text.
pub(crate) fn merge_text(format: ConfigFormat, raw: Option<&str>, cli_path: &str) -> Result<String, String> {
    let text = raw.map(strip_utf8_bom).unwrap_or("");
    match format {
        ConfigFormat::McpServersJson => merge_json_section(text, "mcpServers", build_mcp_servers_entry(cli_path)),
        ConfigFormat::OpenCodeJson => merge_json_section(text, "mcp", build_opencode_entry(cli_path)),
        ConfigFormat::CodexToml => merge_codex_toml(text, cli_path),
    }
}

/// Parses `raw` and removes `ferryx-vault`. Caller must inspect for Ferryx ownership first.
pub(crate) fn remove_text(format: ConfigFormat, raw: &str) -> Result<String, String> {
    let text = strip_utf8_bom(raw);
    match format {
        ConfigFormat::McpServersJson => remove_json_section(text, "mcpServers"),
        ConfigFormat::OpenCodeJson => remove_json_section(text, "mcp"),
        ConfigFormat::CodexToml => remove_codex_toml(text),
    }
}

fn strip_utf8_bom(text: &str) -> &str {
    text.strip_prefix('\u{feff}').unwrap_or(text)
}

fn parse_json_object(text: &str) -> Result<JsonMap<String, JsonValue>, String> {
    if text.trim().is_empty() {
        return Ok(JsonMap::new());
    }
    match serde_json::from_str::<JsonValue>(text).map_err(|error| error.to_string())? {
        JsonValue::Object(map) => Ok(map),
        _ => Err("top-level JSON value must be an object".to_owned()),
    }
}

fn render_json_object(map: JsonMap<String, JsonValue>) -> Result<String, String> {
    let mut rendered = serde_json::to_string_pretty(&JsonValue::Object(map)).map_err(|e| e.to_string())?;
    rendered.push('\n');
    Ok(rendered)
}

fn json_strings_match(items: &[JsonValue], expected: &[&str]) -> bool {
    items.len() == expected.len()
        && items.iter().zip(expected.iter()).all(|(item, want)| item.as_str() == Some(*want))
}

fn inspect_json_section(
    text: &str,
    section: &str,
    classify: fn(&JsonValue) -> EntryStatus,
) -> Result<EntryStatus, String> {
    let root = parse_json_object(text)?;
    let Some(section_val) = root.get(section) else {
        return Ok(EntryStatus::Absent);
    };
    let table = section_val
        .as_object()
        .ok_or_else(|| format!("\"{section}\" must be a JSON object"))?;
    Ok(table.get(MCP_SERVER_NAME).map_or(EntryStatus::Absent, classify))
}

fn merge_json_section(text: &str, section: &str, entry: JsonValue) -> Result<String, String> {
    let mut root = parse_json_object(text)?;
    let table = root
        .entry(section.to_owned())
        .or_insert_with(|| JsonValue::Object(JsonMap::new()))
        .as_object_mut()
        .ok_or_else(|| format!("\"{section}\" must be a JSON object"))?;
    table.insert(MCP_SERVER_NAME.to_owned(), entry);
    render_json_object(root)
}

fn remove_json_section(text: &str, section: &str) -> Result<String, String> {
    let mut root = parse_json_object(text)?;
    if let Some(section_val) = root.get_mut(section) {
        let table = section_val
            .as_object_mut()
            .ok_or_else(|| format!("\"{section}\" must be a JSON object"))?;
        table.retain(|key, _| key != MCP_SERVER_NAME);
    }
    render_json_object(root)
}

fn build_mcp_servers_entry(cli_path: &str) -> JsonValue {
    let args = MCP_ARGS.iter().map(|arg| JsonValue::String((*arg).to_owned())).collect();
    let mut entry = JsonMap::new();
    entry.insert("command".to_owned(), JsonValue::String(cli_path.to_owned()));
    entry.insert("args".to_owned(), JsonValue::Array(args));
    JsonValue::Object(entry)
}

fn classify_mcp_servers_entry(entry: &JsonValue) -> EntryStatus {
    let Some(obj) = entry.as_object() else { return EntryStatus::UserModified };
    let Some(command) = obj.get("command").and_then(JsonValue::as_str) else {
        return EntryStatus::UserModified;
    };
    let Some(args) = obj.get("args").and_then(JsonValue::as_array) else {
        return EntryStatus::UserModified;
    };
    if !is_ferryx_cli_executable(command) || !json_strings_match(args, &MCP_ARGS) {
        return EntryStatus::UserModified;
    }
    for (key, value) in obj {
        match key.as_str() {
            "command" | "args" => {}
            "type" if value.as_str() == Some("stdio") => {}
            "env" if value.as_object().is_some_and(JsonMap::is_empty) => {}
            _ => return EntryStatus::UserModified,
        }
    }
    EntryStatus::FerryxOwned { cli_path: command.to_owned() }
}

fn build_opencode_entry(cli_path: &str) -> JsonValue {
    let mut command = Vec::with_capacity(1 + MCP_ARGS.len());
    command.push(JsonValue::String(cli_path.to_owned()));
    command.extend(MCP_ARGS.iter().map(|arg| JsonValue::String((*arg).to_owned())));
    let mut entry = JsonMap::new();
    entry.insert("type".to_owned(), JsonValue::String("local".to_owned()));
    entry.insert("command".to_owned(), JsonValue::Array(command));
    entry.insert("enabled".to_owned(), JsonValue::Bool(true));
    JsonValue::Object(entry)
}

fn classify_opencode_entry(entry: &JsonValue) -> EntryStatus {
    let Some(obj) = entry.as_object() else { return EntryStatus::UserModified };
    if obj.get("type").and_then(JsonValue::as_str) != Some("local") {
        return EntryStatus::UserModified;
    }
    let Some(command) = obj.get("command").and_then(JsonValue::as_array) else {
        return EntryStatus::UserModified;
    };
    let Some((first, tail)) = command.split_first() else { return EntryStatus::UserModified };
    let Some(exe) = first.as_str() else { return EntryStatus::UserModified };
    if !is_ferryx_cli_executable(exe) || !json_strings_match(tail, &MCP_ARGS) {
        return EntryStatus::UserModified;
    }
    for (key, value) in obj {
        match key.as_str() {
            "type" | "command" => {}
            "enabled" if value.as_bool() == Some(true) => {}
            _ => return EntryStatus::UserModified,
        }
    }
    EntryStatus::FerryxOwned { cli_path: exe.to_owned() }
}

fn parse_toml_table(text: &str) -> Result<toml::Table, String> {
    if text.trim().is_empty() {
        return Ok(toml::Table::new());
    }
    toml::from_str::<toml::Table>(text).map_err(|error| error.to_string())
}

fn classify_codex_toml_entry(entry: &toml::Value) -> EntryStatus {
    let Some(table) = entry.as_table() else { return EntryStatus::UserModified };
    let Some(command) = table.get("command").and_then(toml::Value::as_str) else {
        return EntryStatus::UserModified;
    };
    let Some(args) = table.get("args").and_then(toml::Value::as_array) else {
        return EntryStatus::UserModified;
    };
    let args_match = args.len() == MCP_ARGS.len()
        && args.iter().zip(MCP_ARGS.iter()).all(|(item, want)| item.as_str() == Some(*want));
    if !is_ferryx_cli_executable(command) || !args_match {
        return EntryStatus::UserModified;
    }
    for (key, value) in table {
        match key.as_str() {
            "command" | "args" => {}
            "env" if value.as_table().is_some_and(toml::Table::is_empty) => {}
            _ => return EntryStatus::UserModified,
        }
    }
    EntryStatus::FerryxOwned { cli_path: command.to_owned() }
}

fn inspect_codex_toml(text: &str) -> Result<EntryStatus, String> {
    let root = parse_toml_table(text)?;
    let Some(servers_val) = root.get("mcp_servers") else { return Ok(EntryStatus::Absent) };
    let servers = servers_val
        .as_table()
        .ok_or_else(|| "\"mcp_servers\" must be a TOML table".to_owned())?;
    Ok(servers.get(MCP_SERVER_NAME).map_or(EntryStatus::Absent, classify_codex_toml_entry))
}

fn merge_codex_toml(text: &str, cli_path: &str) -> Result<String, String> {
    let mut root = parse_toml_table(text)?;
    let servers = root
        .entry("mcp_servers".to_owned())
        .or_insert_with(|| toml::Value::Table(toml::Table::new()))
        .as_table_mut()
        .ok_or_else(|| "\"mcp_servers\" must be a TOML table".to_owned())?;
    let args = MCP_ARGS.iter().map(|arg| toml::Value::String((*arg).to_owned())).collect();
    let mut entry = toml::Table::new();
    entry.insert("command".to_owned(), toml::Value::String(cli_path.to_owned()));
    entry.insert("args".to_owned(), toml::Value::Array(args));
    servers.insert(MCP_SERVER_NAME.to_owned(), toml::Value::Table(entry));
    toml::to_string_pretty(&root).map_err(|error| error.to_string())
}

fn remove_codex_toml(text: &str) -> Result<String, String> {
    let mut root = parse_toml_table(text)?;
    if let Some(servers_val) = root.get_mut("mcp_servers") {
        let servers = servers_val
            .as_table_mut()
            .ok_or_else(|| "\"mcp_servers\" must be a TOML table".to_owned())?;
        servers.remove(MCP_SERVER_NAME);
    }
    toml::to_string_pretty(&root).map_err(|error| error.to_string())
}
