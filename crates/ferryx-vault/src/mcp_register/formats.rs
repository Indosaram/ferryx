//! Format-preserving config edits for opt-in MCP registration.
//!
//! These files belong to the user. Classification parses a document with `serde_json` / `toml`,
//! but every mutation splices only the Ferryx server's member into the original text: sibling
//! servers, unrelated settings, key order, comments and indentation stay byte-identical. The
//! spliced text is re-parsed before it is returned, so a document that cannot be parsed is never
//! written and never backed up.

use serde_json::{Map as JsonMap, Value as JsonValue};

use super::McpServerSpec;

/// Serialization layout used by an agent's MCP configuration file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfigFormat {
    /// JSON object with `"mcpServers": { "<name>": { "command": ..., "args": [...] } }` (Claude, mhc).
    McpServersJson,
    /// TOML document with `[mcp_servers.<name>]` `command = "..."` `args = [...]` (Codex).
    CodexToml,
    /// JSON object with `"mcp": { "<name>": { "type": "local", "command": [...], "enabled": true } }` (OpenCode).
    OpenCodeJson,
}

/// Ownership classification of the `ferryx-vault` entry inside a parsed config document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EntryStatus {
    Absent,
    FerryxOwned { cli_path: String },
    UserModified,
}

/// Returns `true` when `executable` names the Ferryx CLI, the only binary that serves `vault mcp`.
///
/// A bare `ferryx` binary is the desktop app and its daemon, and an unrelated program that happens
/// to be called `ferryx` must never be mistaken for the CLI: if Ferryx does not recognise the entry
/// it leaves it alone instead of rewriting or deleting it.
pub fn is_ferryx_cli_executable(executable: &str) -> bool {
    let trimmed = executable.trim();
    if trimmed.is_empty() {
        return false;
    }
    let name = trimmed.rsplit(['/', '\\']).next().unwrap_or(trimmed);
    matches!(name, "ferryx-cli" | "ferryx-cli.exe")
}

/// Parses `raw` according to `format` and classifies the `ferryx-vault` entry, if any.
pub fn inspect_text(
    format: ConfigFormat,
    server: McpServerSpec,
    raw: &str,
) -> Result<EntryStatus, String> {
    let text = strip_utf8_bom(raw);
    match format {
        ConfigFormat::McpServersJson => {
            inspect_json_section(text, "mcpServers", server, classify_mcp_servers_entry)
        }
        ConfigFormat::OpenCodeJson => {
            inspect_json_section(text, "mcp", server, classify_opencode_entry)
        }
        ConfigFormat::CodexToml => inspect_codex_toml(text, server),
    }
}

/// Whether a Ferryx-owned entry was written by a build that did not set the Codex tool timeout.
pub fn lacks_tool_timeout(format: ConfigFormat, server: McpServerSpec, raw: &str) -> bool {
    format == ConfigFormat::CodexToml
        && parse_toml_table(strip_utf8_bom(raw)).is_ok_and(|root| {
            root.get("mcp_servers")
                .and_then(|servers| servers.get(server.name))
                .is_some_and(|entry| entry.get("tool_timeout_sec").is_none())
        })
}

/// Splices the Ferryx-owned `ferryx-vault` entry, pointing at `cli_path`, into `raw`.
///
/// Every byte Ferryx does not own is preserved exactly; only the entry (or the missing section)
/// is inserted or replaced.
pub fn merge_text(
    format: ConfigFormat,
    server: McpServerSpec,
    raw: Option<&str>,
    cli_path: &str,
) -> Result<String, String> {
    let (bom, text) = raw.map(split_utf8_bom).unwrap_or(("", ""));
    let merged = match format {
        ConfigFormat::McpServersJson => merge_json_section(
            text,
            "mcpServers",
            server,
            build_mcp_servers_entry(server, cli_path),
        ),
        ConfigFormat::OpenCodeJson => {
            merge_json_section(text, "mcp", server, build_opencode_entry(server, cli_path))
        }
        ConfigFormat::CodexToml => merge_codex_toml(text, server, cli_path),
    }?;
    Ok(format!("{bom}{merged}"))
}

/// Removes `ferryx-vault` from `raw`, preserving every other byte. The caller classifies ownership
/// first: a user-modified entry is never removed.
pub fn remove_text(
    format: ConfigFormat,
    server: McpServerSpec,
    raw: &str,
) -> Result<String, String> {
    let (bom, text) = split_utf8_bom(raw);
    let stripped = match format {
        ConfigFormat::McpServersJson => remove_json_section(text, "mcpServers", server),
        ConfigFormat::OpenCodeJson => remove_json_section(text, "mcp", server),
        ConfigFormat::CodexToml => remove_codex_toml(text, server),
    }?;
    Ok(format!("{bom}{stripped}"))
}

fn split_utf8_bom(text: &str) -> (&str, &str) {
    match text.strip_prefix('\u{feff}') {
        Some(rest) => ("\u{feff}", rest),
        None => ("", text),
    }
}

fn strip_utf8_bom(text: &str) -> &str {
    split_utf8_bom(text).1
}

fn json_strings_match(items: &[JsonValue], expected: &[&str]) -> bool {
    items.len() == expected.len()
        && items
            .iter()
            .zip(expected.iter())
            .all(|(item, want)| item.as_str() == Some(*want))
}

// ---------------------------------------------------------------- classification (read-only)

fn parse_json_object(text: &str) -> Result<JsonMap<String, JsonValue>, String> {
    if text.trim().is_empty() {
        return Ok(JsonMap::new());
    }
    match serde_json::from_str::<JsonValue>(text).map_err(|error| error.to_string())? {
        JsonValue::Object(map) => Ok(map),
        _ => Err("top-level JSON value must be an object".to_owned()),
    }
}

fn inspect_json_section(
    text: &str,
    section: &str,
    server: McpServerSpec,
    classify: fn(&JsonValue, McpServerSpec) -> EntryStatus,
) -> Result<EntryStatus, String> {
    let root = parse_json_object(text)?;
    let Some(section_val) = root.get(section) else {
        return Ok(EntryStatus::Absent);
    };
    let table = section_val
        .as_object()
        .ok_or_else(|| format!("\"{section}\" must be a JSON object"))?;
    Ok(table
        .get(server.name)
        .map_or(EntryStatus::Absent, |entry| classify(entry, server)))
}

fn classify_mcp_servers_entry(entry: &JsonValue, server: McpServerSpec) -> EntryStatus {
    let Some(obj) = entry.as_object() else {
        return EntryStatus::UserModified;
    };
    let Some(command) = obj.get("command").and_then(JsonValue::as_str) else {
        return EntryStatus::UserModified;
    };
    let Some(args) = obj.get("args").and_then(JsonValue::as_array) else {
        return EntryStatus::UserModified;
    };
    if !is_ferryx_cli_executable(command) || !json_strings_match(args, server.args) {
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
    EntryStatus::FerryxOwned {
        cli_path: command.to_owned(),
    }
}

fn classify_opencode_entry(entry: &JsonValue, server: McpServerSpec) -> EntryStatus {
    let Some(obj) = entry.as_object() else {
        return EntryStatus::UserModified;
    };
    if obj.get("type").and_then(JsonValue::as_str) != Some("local") {
        return EntryStatus::UserModified;
    }
    let Some(command) = obj.get("command").and_then(JsonValue::as_array) else {
        return EntryStatus::UserModified;
    };
    let Some((first, tail)) = command.split_first() else {
        return EntryStatus::UserModified;
    };
    let Some(exe) = first.as_str() else {
        return EntryStatus::UserModified;
    };
    if !is_ferryx_cli_executable(exe) || !json_strings_match(tail, server.args) {
        return EntryStatus::UserModified;
    }
    for (key, value) in obj {
        match key.as_str() {
            "type" | "command" => {}
            "enabled" if value.as_bool() == Some(true) => {}
            _ => return EntryStatus::UserModified,
        }
    }
    EntryStatus::FerryxOwned {
        cli_path: exe.to_owned(),
    }
}

fn parse_toml_table(text: &str) -> Result<toml::Table, String> {
    if text.trim().is_empty() {
        return Ok(toml::Table::new());
    }
    toml::from_str::<toml::Table>(text).map_err(|error| error.to_string())
}

fn inspect_codex_toml(text: &str, server: McpServerSpec) -> Result<EntryStatus, String> {
    let root = parse_toml_table(text)?;
    let Some(servers_val) = root.get("mcp_servers") else {
        return Ok(EntryStatus::Absent);
    };
    let servers = servers_val
        .as_table()
        .ok_or_else(|| "\"mcp_servers\" must be a TOML table".to_owned())?;
    Ok(servers
        .get(server.name)
        .map_or(EntryStatus::Absent, |entry| {
            classify_codex_toml_entry(entry, server)
        }))
}

fn classify_codex_toml_entry(entry: &toml::Value, server: McpServerSpec) -> EntryStatus {
    let Some(table) = entry.as_table() else {
        return EntryStatus::UserModified;
    };
    let Some(command) = table.get("command").and_then(toml::Value::as_str) else {
        return EntryStatus::UserModified;
    };
    let Some(args) = table.get("args").and_then(toml::Value::as_array) else {
        return EntryStatus::UserModified;
    };
    let args_match = args.len() == server.args.len()
        && args
            .iter()
            .zip(server.args.iter())
            .all(|(item, want)| item.as_str() == Some(*want));
    if !is_ferryx_cli_executable(command) || !args_match {
        return EntryStatus::UserModified;
    }
    for (key, value) in table {
        match key.as_str() {
            "command" | "args" => {}
            "env" if value.as_table().is_some_and(toml::Table::is_empty) => {}
            "tool_timeout_sec" if value.is_integer() || value.is_float() => {}
            _ => return EntryStatus::UserModified,
        }
    }
    EntryStatus::FerryxOwned {
        cli_path: command.to_owned(),
    }
}

// ---------------------------------------------------------------- JSON splicing

/// Byte span of one member of a JSON object, as found in the original text.
#[derive(Debug, Clone, Copy)]
struct JsonMember {
    key_start: usize,
    key_end: usize,
    value_start: usize,
    value_end: usize,
    comma_before: Option<usize>,
    comma_after: Option<usize>,
}

fn skip_json_ws(bytes: &[u8], mut index: usize) -> usize {
    while index < bytes.len() && matches!(bytes[index], b' ' | b'\t' | b'\n' | b'\r') {
        index += 1;
    }
    index
}

fn scan_json_string(bytes: &[u8], start: usize) -> Result<usize, String> {
    if bytes.get(start) != Some(&b'"') {
        return Err("expected a JSON string".to_owned());
    }
    let mut index = start + 1;
    while index < bytes.len() {
        match bytes[index] {
            b'\\' => index += 2,
            b'"' => return Ok(index + 1),
            _ => index += 1,
        }
    }
    Err("unterminated JSON string".to_owned())
}

fn scan_json_value(bytes: &[u8], start: usize) -> Result<usize, String> {
    let index = skip_json_ws(bytes, start);
    match bytes.get(index) {
        Some(b'"') => scan_json_string(bytes, index),
        Some(b'{') | Some(b'[') => {
            let mut depth = 0usize;
            let mut cursor = index;
            while cursor < bytes.len() {
                match bytes[cursor] {
                    b'"' => {
                        cursor = scan_json_string(bytes, cursor)?;
                        continue;
                    }
                    b'{' | b'[' => {
                        depth += 1;
                        cursor += 1;
                    }
                    b'}' | b']' => {
                        depth = depth.saturating_sub(1);
                        cursor += 1;
                        if depth == 0 {
                            return Ok(cursor);
                        }
                    }
                    _ => cursor += 1,
                }
            }
            Err("unterminated JSON container".to_owned())
        }
        Some(_) => {
            let mut cursor = index;
            while cursor < bytes.len()
                && !matches!(
                    bytes[cursor],
                    b',' | b'}' | b']' | b' ' | b'\t' | b'\n' | b'\r'
                )
            {
                cursor += 1;
            }
            if cursor == index {
                Err("empty JSON value".to_owned())
            } else {
                Ok(cursor)
            }
        }
        None => Err("missing JSON value".to_owned()),
    }
}

/// Every member of the object that starts at `object_start`.
fn json_members(text: &str, object_start: usize) -> Result<Vec<JsonMember>, String> {
    let bytes = text.as_bytes();
    if bytes.get(object_start) != Some(&b'{') {
        return Err("expected a JSON object".to_owned());
    }
    let mut members = Vec::new();
    let mut cursor = skip_json_ws(bytes, object_start + 1);
    if bytes.get(cursor) == Some(&b'}') {
        return Ok(members);
    }
    let mut comma_before = None;
    loop {
        cursor = skip_json_ws(bytes, cursor);
        let key_start = cursor;
        let key_end = scan_json_string(bytes, key_start)?;
        let mut after_key = skip_json_ws(bytes, key_end);
        if bytes.get(after_key) != Some(&b':') {
            return Err("expected ':' after a JSON key".to_owned());
        }
        after_key = skip_json_ws(bytes, after_key + 1);
        let value_end = scan_json_value(bytes, after_key)?;
        let after_value = skip_json_ws(bytes, value_end);
        let comma_after = match bytes.get(after_value) {
            Some(b',') => Some(after_value),
            Some(b'}') => None,
            _ => return Err("expected ',' or '}' in a JSON object".to_owned()),
        };
        members.push(JsonMember {
            key_start,
            key_end,
            value_start: after_key,
            value_end,
            comma_before,
            comma_after,
        });
        match comma_after {
            Some(comma) => {
                comma_before = Some(comma);
                cursor = comma + 1;
            }
            None => return Ok(members),
        }
    }
}

fn json_root_object_start(text: &str) -> Result<usize, String> {
    let start = skip_json_ws(text.as_bytes(), 0);
    if text.as_bytes().get(start) != Some(&b'{') {
        return Err("top-level JSON value must be an object".to_owned());
    }
    Ok(start)
}

fn line_indent(text: &str, position: usize) -> String {
    let bytes = text.as_bytes();
    let line_start = bytes[..position.min(bytes.len())]
        .iter()
        .rposition(|byte| *byte == b'\n')
        .map_or(0, |index| index + 1);
    text[line_start..position.min(text.len())]
        .chars()
        .take_while(|ch| *ch == ' ' || *ch == '\t')
        .collect()
}

fn line_start(text: &str, position: usize) -> usize {
    let bytes = text.as_bytes();
    let start = bytes[..position.min(bytes.len())]
        .iter()
        .rposition(|byte| *byte == b'\n')
        .map_or(0, |index| index + 1);
    if text[start..position.min(text.len())]
        .chars()
        .all(|ch| ch == ' ' || ch == '\t')
    {
        start
    } else {
        position
    }
}

fn render_json_value(value: &JsonValue, indent: &str) -> Result<String, String> {
    let pretty = serde_json::to_string_pretty(value).map_err(|error| error.to_string())?;
    Ok(pretty
        .split('\n')
        .enumerate()
        .map(|(index, line)| {
            if index == 0 {
                line.to_owned()
            } else {
                format!("{indent}{line}")
            }
        })
        .collect::<Vec<_>>()
        .join("\n"))
}

fn quote_json(raw: &str) -> String {
    serde_json::to_string(raw).unwrap_or_else(|_| String::from("\"\""))
}

fn validate_json_object(text: &str) -> Result<(), String> {
    match serde_json::from_str::<JsonValue>(text) {
        Ok(JsonValue::Object(_)) => Ok(()),
        Ok(_) => Err("top-level JSON value must be an object".to_owned()),
        Err(error) => Err(error.to_string()),
    }
}

/// Replaces `name`'s value, or inserts the member before the object's closing brace.
fn upsert_json_member(
    text: &str,
    object_start: usize,
    name: &str,
    entry: &JsonValue,
    empty_member_indent: &str,
    close_indent: &str,
) -> Result<String, String> {
    let members = json_members(text, object_start)?;
    let quoted_name = quote_json(name);
    if let Some(existing) = members
        .iter()
        .find(|member| text[member.key_start..member.key_end] == quoted_name)
    {
        let indent = line_indent(text, existing.key_start);
        let rendered = render_json_value(entry, &indent)?;
        let mut out = String::with_capacity(text.len() + rendered.len());
        out.push_str(&text[..existing.value_start]);
        out.push_str(&rendered);
        out.push_str(&text[existing.value_end..]);
        return Ok(out);
    }
    let mut out = String::with_capacity(text.len() + 128);
    match members.last() {
        Some(last) => {
            let indent = line_indent(text, last.key_start);
            out.push_str(&text[..last.value_end]);
            out.push_str(",\n");
            out.push_str(&indent);
            out.push_str(&quoted_name);
            out.push_str(": ");
            out.push_str(&render_json_value(entry, &indent)?);
            out.push_str(&text[last.value_end..]);
        }
        None => {
            out.push_str(&text[..object_start + 1]);
            out.push('\n');
            out.push_str(empty_member_indent);
            out.push_str(&quoted_name);
            out.push_str(": ");
            out.push_str(&render_json_value(entry, empty_member_indent)?);
            out.push('\n');
            out.push_str(close_indent);
            out.push_str(&text[object_start + 1..]);
        }
    }
    Ok(out)
}

fn merge_json_section(
    text: &str,
    section: &str,
    server: McpServerSpec,
    entry: JsonValue,
) -> Result<String, String> {
    let (text, trailing_newline) = if text.trim().is_empty() {
        ("{}", "\n")
    } else {
        (text, "")
    };
    let root_start = json_root_object_start(text)?;
    let root_members = json_members(text, root_start)?;
    let quoted_section = quote_json(section);
    let merged = match root_members
        .iter()
        .find(|member| text[member.key_start..member.key_end] == quoted_section)
    {
        Some(section_member) => {
            if text.as_bytes().get(section_member.value_start) != Some(&b'{') {
                return Err(format!("\"{section}\" must be a JSON object"));
            }
            let section_indent = line_indent(text, section_member.key_start);
            upsert_json_member(
                text,
                section_member.value_start,
                server.name,
                &entry,
                &format!("{section_indent}  "),
                &section_indent,
            )?
        }
        None => {
            let mut section_map = JsonMap::new();
            section_map.insert(server.name.to_owned(), entry);
            let member_indent = root_members
                .last()
                .map_or_else(|| "  ".to_owned(), |last| line_indent(text, last.key_start));
            let close_indent = line_indent(text, root_start);
            upsert_json_member(
                text,
                root_start,
                section,
                &JsonValue::Object(section_map),
                &member_indent,
                &close_indent,
            )?
        }
    };
    validate_json_object(&merged)?;
    Ok(format!("{merged}{trailing_newline}"))
}

fn remove_json_section(text: &str, section: &str, server: McpServerSpec) -> Result<String, String> {
    if text.trim().is_empty() {
        return Ok(text.to_owned());
    }
    let root_start = json_root_object_start(text)?;
    let root_members = json_members(text, root_start)?;
    let quoted_section = quote_json(section);
    let Some(section_member) = root_members
        .iter()
        .find(|member| text[member.key_start..member.key_end] == quoted_section)
    else {
        return Ok(text.to_owned());
    };
    if text.as_bytes().get(section_member.value_start) != Some(&b'{') {
        return Err(format!("\"{section}\" must be a JSON object"));
    }
    let members = json_members(text, section_member.value_start)?;
    let quoted_name = quote_json(server.name);
    let Some(target) = members
        .iter()
        .find(|member| text[member.key_start..member.key_end] == quoted_name)
    else {
        return Ok(text.to_owned());
    };
    let object_end = scan_json_value(text.as_bytes(), section_member.value_start)?;
    let removed = if members.len() == 1 {
        format!(
            "{}{{}}{}",
            &text[..section_member.value_start],
            &text[object_end..]
        )
    } else if let Some(comma) = target.comma_after {
        let start = line_start(text, target.key_start);
        let bytes = text.as_bytes();
        let mut end = comma + 1;
        while end < bytes.len() && matches!(bytes[end], b' ' | b'\t') {
            end += 1;
        }
        if bytes.get(end) == Some(&b'\r') {
            end += 1;
        }
        if bytes.get(end) == Some(&b'\n') {
            end += 1;
        }
        format!("{}{}", &text[..start], &text[end..])
    } else {
        let start = target
            .comma_before
            .unwrap_or_else(|| line_start(text, target.key_start));
        format!("{}{}", &text[..start], &text[target.value_end..])
    };
    validate_json_object(&removed)?;
    Ok(removed)
}

fn build_mcp_servers_entry(server: McpServerSpec, cli_path: &str) -> JsonValue {
    let args = server
        .args
        .iter()
        .map(|arg| JsonValue::String((*arg).to_owned()))
        .collect();
    let mut entry = JsonMap::new();
    entry.insert("command".to_owned(), JsonValue::String(cli_path.to_owned()));
    entry.insert("args".to_owned(), JsonValue::Array(args));
    JsonValue::Object(entry)
}

fn build_opencode_entry(server: McpServerSpec, cli_path: &str) -> JsonValue {
    let mut command = Vec::with_capacity(1 + server.args.len());
    command.push(JsonValue::String(cli_path.to_owned()));
    command.extend(
        server
            .args
            .iter()
            .map(|arg| JsonValue::String((*arg).to_owned())),
    );
    let mut entry = JsonMap::new();
    entry.insert("type".to_owned(), JsonValue::String("local".to_owned()));
    entry.insert("command".to_owned(), JsonValue::Array(command));
    entry.insert("enabled".to_owned(), JsonValue::Bool(true));
    JsonValue::Object(entry)
}

// ---------------------------------------------------------------- TOML splicing

fn toml_basic_string(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len() + 2);
    out.push('"');
    for ch in raw.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            ch if (ch as u32) < 0x20 || ch as u32 == 0x7f => {
                out.push_str(&format!("\\u{:04X}", ch as u32));
            }
            ch => out.push(ch),
        }
    }
    out.push('"');
    out
}

fn toml_lines_with_offsets(text: &str) -> Vec<(usize, &str)> {
    let mut lines = Vec::new();
    let mut start = 0usize;
    for (index, ch) in text.char_indices() {
        if ch == '\n' {
            lines.push((start, &text[start..index + 1]));
            start = index + 1;
        }
    }
    if start < text.len() {
        lines.push((start, &text[start..]));
    }
    lines
}

/// The dotted path of a `[table]` header line, ignoring any trailing comment.
fn toml_header_path(line: &str) -> Option<Vec<String>> {
    let trimmed = line.trim();
    if !trimmed.starts_with('[') || trimmed.starts_with("[[") {
        return None;
    }
    let close = trimmed[1..].find(']')? + 1;
    let inner = &trimmed[1..close];
    let mut parts = Vec::new();
    for raw in inner.split('.') {
        let part = raw.trim();
        if part.is_empty() {
            return None;
        }
        let unquoted = part
            .strip_prefix('"')
            .and_then(|rest| rest.strip_suffix('"'))
            .or_else(|| {
                part.strip_prefix('\'')
                    .and_then(|rest| rest.strip_suffix('\''))
            })
            .unwrap_or(part);
        parts.push(unquoted.to_owned());
    }
    Some(parts)
}

fn is_our_codex_table(path: &[String], server: McpServerSpec) -> bool {
    path.len() >= 2 && path[0] == "mcp_servers" && path[1] == server.name
}

/// Byte span of the `[mcp_servers.ferryx-vault]` block and any of its sub-tables, with trailing
/// blank lines excluded so removal never eats the separator before the next table.
fn codex_ferryx_block_span(text: &str, server: McpServerSpec) -> Option<(usize, usize)> {
    let mut start: Option<usize> = None;
    let mut end = 0usize;
    for (offset, line) in toml_lines_with_offsets(text) {
        if let Some(path) = toml_header_path(line) {
            if is_our_codex_table(&path, server) {
                if start.is_none() {
                    start = Some(offset);
                }
                end = offset + line.len();
                continue;
            }
            if start.is_some() {
                break;
            }
            continue;
        }
        if start.is_some() {
            end = offset + line.len();
        }
    }
    let start = start?;
    Some((start, trim_trailing_blank_lines(text, start, end)))
}

/// Byte span of a `ferryx-vault = {...}` key line inside the `[mcp_servers]` table, for the inline
/// spelling some users write instead of a dedicated table.
fn codex_inline_key_span(text: &str, server: McpServerSpec) -> Option<(usize, usize)> {
    let mut in_servers = false;
    for (offset, line) in toml_lines_with_offsets(text) {
        if let Some(path) = toml_header_path(line) {
            in_servers = path.len() == 1 && path[0] == "mcp_servers";
            continue;
        }
        if !in_servers {
            continue;
        }
        let trimmed = line.trim_start();
        let key = trimmed.split('=').next()?.trim();
        let key = key
            .strip_prefix('"')
            .and_then(|rest| rest.strip_suffix('"'))
            .or_else(|| {
                key.strip_prefix('\'')
                    .and_then(|rest| rest.strip_suffix('\''))
            })
            .unwrap_or(key);
        if key == server.name && trimmed.contains('=') {
            return Some((offset, offset + line.len()));
        }
    }
    None
}

fn trim_trailing_blank_lines(text: &str, start: usize, end: usize) -> usize {
    if start >= end {
        return end;
    }
    let mut cut = start;
    for (offset, line) in toml_lines_with_offsets(&text[start..end]) {
        if !line.trim().is_empty() {
            cut = start + offset + line.len();
        }
    }
    cut.max(start)
}

/// Codex ends a tool call after 60 s by default, before an owner had time to answer. This outlives
/// the longest wait of a Ferryx tool.
const CODEX_TOOL_TIMEOUT_SECS: u64 = 360;

fn codex_block(server: McpServerSpec, cli_path: &str) -> String {
    let args = server
        .args
        .iter()
        .map(|arg| toml_basic_string(arg))
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "[mcp_servers.{}]\ncommand = {}\nargs = [{args}]\ntool_timeout_sec = {CODEX_TOOL_TIMEOUT_SECS}\n",
        server.name,
        toml_basic_string(cli_path)
    )
}

fn codex_has_ferryx_entry(text: &str, server: McpServerSpec) -> Result<bool, String> {
    let root = parse_toml_table(text)?;
    Ok(root
        .get("mcp_servers")
        .and_then(toml::Value::as_table)
        .is_some_and(|servers| servers.contains_key(server.name)))
}

fn validate_toml(text: &str) -> Result<(), String> {
    parse_toml_table(text).map(|_| ())
}

fn merge_codex_toml(text: &str, server: McpServerSpec, cli_path: &str) -> Result<String, String> {
    let block = codex_block(server, cli_path);
    let merged = if let Some((start, end)) = codex_ferryx_block_span(text, server) {
        format!("{}{block}{}", &text[..start], &text[end..])
    } else if let Some((start, end)) = codex_inline_key_span(text, server) {
        format!("{}{}{}", &text[..start], block, &text[end..])
    } else if codex_has_ferryx_entry(text, server)? {
        return Err(format!(
            "the {} entry exists in a TOML form Ferryx cannot splice byte-safely; edit it manually",
            server.name
        ));
    } else {
        // One blank line separates the new table from the user's last line. A file that did not end
        // in a newline gains one here, and `remove_codex_toml` leaves exactly one behind, so the
        // only byte an install/uninstall round trip may move is that EOF newline.
        let mut out = text.to_owned();
        if !out.is_empty() && !out.ends_with('\n') {
            out.push('\n');
        }
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(&block);
        out
    };
    validate_toml(&merged)?;
    Ok(merged)
}

fn remove_codex_toml(text: &str, server: McpServerSpec) -> Result<String, String> {
    let (start, end) = codex_ferryx_block_span(text, server)
        .or_else(|| codex_inline_key_span(text, server))
        .ok_or_else(|| {
            format!(
                "the {name} entry is not a [mcp_servers.{name}] table, so it cannot be removed without reformatting the file",
                name = server.name
            )
        })?;
    let prefix_before = &text[..start];
    let suffix = &text[end..];
    let prefix = if suffix.is_empty() {
        // Collapse only the separator we may have introduced when appending at EOF. A file that
        // had no trailing newline keeps that shape; a file that did keeps exactly one.
        let trimmed = prefix_before.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            String::new()
        } else if prefix_before.ends_with("\r\n") {
            format!("{trimmed}\r\n")
        } else if prefix_before.ends_with('\n') {
            format!("{trimmed}\n")
        } else {
            trimmed.to_owned()
        }
    } else {
        prefix_before.to_owned()
    };
    let removed = format!("{prefix}{suffix}");
    validate_toml(&removed)?;
    Ok(removed)
}
