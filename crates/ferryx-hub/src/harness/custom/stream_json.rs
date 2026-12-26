//! The `stream-json` format: one JSON event per line, read into text and tool events. A line that
//! is not a JSON object is part of the reply as it stands.

use std::sync::PoisonError;

use serde_json::{Map, Value};

use super::super::{record_tool_call_event, HarnessStreamEvent};
use super::Reply;

/// The unfinished line, and whether text already arrived in increments.
#[derive(Default)]
pub(super) struct Lines {
    partial: String,
    saw_deltas: bool,
    /// A tool started since the last text: the next text starts a new paragraph.
    pub(super) block_ended: bool,
}

fn text_of<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value.get(key).and_then(Value::as_str)
}

fn parts(obj: &Map<String, Value>) -> impl Iterator<Item = &Value> {
    obj.get("message")
        .and_then(|message| message.get("content"))
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
}

fn summary(input: Option<&Value>) -> Option<String> {
    let map = input?.as_object()?;
    ["command", "file_path", "path", "pattern", "query", "url"]
        .iter()
        .filter_map(|key| map.get(*key).and_then(Value::as_str))
        .map(str::trim)
        .find(|value| !value.is_empty())
        .map(|value| value.chars().take(160).collect())
}

/// Every token a result's `usage` counts, in either spelling CLIs use; `None` when it counts none.
fn tokens_in(usage: &Value) -> Option<u64> {
    [
        ["input_tokens", "inputTokens"],
        ["output_tokens", "outputTokens"],
        ["cache_read_input_tokens", "cacheReadTokens"],
        ["cache_creation_input_tokens", "cacheWriteTokens"],
    ]
    .iter()
    .filter_map(|names| {
        names
            .iter()
            .find_map(|name| usage.get(*name).and_then(Value::as_u64))
    })
    .reduce(u64::saturating_add)
}

impl Reply {
    pub(super) fn stream_json(&mut self, text: &str) {
        self.lines.partial.push_str(text);
        while let Some(end) = self.lines.partial.find('\n') {
            let line: String = self.lines.partial.drain(..=end).collect();
            self.line(&line);
        }
    }

    /// A last line that ended without a newline.
    pub(super) fn last_line(&mut self) {
        let line = std::mem::take(&mut self.lines.partial);
        self.line(&line);
    }

    fn line(&mut self, line: &str) {
        if line.trim().is_empty() {
            return;
        }
        match serde_json::from_str::<Value>(line.trim()) {
            Ok(Value::Object(obj)) => self.event(&obj),
            _ => self.delta(line),
        }
    }

    fn delta(&mut self, text: &str) {
        self.lines.saw_deltas |= !text.is_empty();
        self.emit(text);
    }

    fn event(&mut self, obj: &Map<String, Value>) {
        let field = |key: &str| obj.get(key).and_then(Value::as_str);
        let flag = |value: Option<&Value>| value.and_then(Value::as_bool).unwrap_or(false);
        match field("type").unwrap_or("") {
            "stream_event" => {
                if let Some(inner) = obj.get("event").and_then(Value::as_object) {
                    self.event(inner);
                }
            }
            "content_block_delta" => {
                let delta = obj
                    .get("delta")
                    .filter(|d| text_of(d, "type") == Some("text_delta"));
                if let Some(text) = delta.and_then(|d| text_of(d, "text")) {
                    self.delta(text);
                }
            }
            "content_block_start" => {
                let block = obj.get("content_block");
                if let Some(block) = block.filter(|b| text_of(b, "type") == Some("tool_use")) {
                    self.tool_start(text_of(block, "id"), text_of(block, "name"), None);
                }
            }
            "assistant" => {
                for part in parts(obj) {
                    match text_of(part, "type") {
                        // The whole message repeats what already came in increments.
                        Some("text") if !self.lines.saw_deltas => {
                            if let Some(text) = text_of(part, "text") {
                                self.emit(text);
                            }
                        }
                        Some("tool_use") => self.tool_start(
                            text_of(part, "id"),
                            text_of(part, "name"),
                            summary(part.get("input")),
                        ),
                        _ => {}
                    }
                }
            }
            "user" => {
                for part in parts(obj).filter(|p| text_of(p, "type") == Some("tool_result")) {
                    let ok = !flag(part.get("is_error"));
                    self.tool_end(text_of(part, "tool_use_id"), None, ok);
                }
            }
            "tool_call" => {
                let id = field("call_id").or_else(|| field("id"));
                let name = field("name").unwrap_or("tool");
                match field("subtype") {
                    Some("started") => self.tool_start(id, Some(name), None),
                    Some("completed") => {
                        self.tool_end(id, Some(name), !flag(obj.get("is_error")));
                    }
                    _ => {}
                }
            }
            "text" => {
                if let Some(text) = field("text") {
                    self.delta(text);
                }
            }
            "result" => {
                if let Some(used) = obj.get("usage").and_then(tokens_in) {
                    self.tokens = Some(self.tokens.unwrap_or(0).max(used));
                }
                if let Some(text) = field("result").filter(|_| self.text.is_empty()) {
                    self.emit(text);
                }
            }
            _ => {}
        }
    }

    /// The name a call was started with.
    fn tool_name(&self, call_id: &str) -> Option<String> {
        let tools = self.tools.lock().unwrap_or_else(PoisonError::into_inner);
        tools
            .iter()
            .find(|tool| tool.call_id == call_id)
            .map(|tool| tool.name.clone())
    }

    fn tool_start(&mut self, id: Option<&str>, name: Option<&str>, summary: Option<String>) {
        let call_id = id.unwrap_or("tool-call").to_owned();
        if self.tool_name(&call_id).is_some() {
            return;
        }
        self.lines.block_ended = true;
        self.tool(HarnessStreamEvent::ToolStart {
            call_id,
            name: name.unwrap_or("tool").to_owned(),
            summary,
        });
    }

    fn tool_end(&mut self, id: Option<&str>, name: Option<&str>, ok: bool) {
        let call_id = id.unwrap_or("tool-call").to_owned();
        let name = name
            .map(str::to_owned)
            .or_else(|| self.tool_name(&call_id))
            .unwrap_or_else(|| "tool".to_owned());
        self.tool(HarnessStreamEvent::ToolEnd {
            call_id,
            name,
            ok,
            summary: None,
        });
    }

    fn tool(&mut self, event: HarnessStreamEvent) {
        record_tool_call_event(&self.tools, &event);
        (self.on_event)(event);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use super::super::super::HarnessKind;
    use super::*;

    /// The reply, tool calls and events of a cursor row's `stdout`, fed in `chunk`-sized pieces.
    fn read(stdout: &str, chunk: usize) -> (String, usize, Vec<HarnessStreamEvent>) {
        let kind = HarnessKind::parse("cursor").unwrap();
        let output = kind
            .one_shot()
            .and_then(|line| line.output.as_ref())
            .unwrap();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&seen);
        let on_event = Arc::new(move |event: HarnessStreamEvent| sink.lock().unwrap().push(event));
        let mut reply = Reply::new(Some(output.format), true, on_event);
        for bytes in stdout.as_bytes().chunks(chunk) {
            reply.push(bytes);
        }
        reply.finish();
        let (text, tools) = reply.into_output();
        let seen = seen.lock().unwrap().clone();
        (text, tools.len(), seen)
    }

    #[test]
    fn events_become_text_and_tool_calls_and_never_raw_json() {
        let stdout = concat!(
            r#"{"type":"system","subtype":"init"}"#,
            "\n",
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"héllo"}]}}"#,
            "\n",
            r#"{"type":"tool_call","subtype":"started","call_id":"c","name":"Read"}"#,
            "\n",
            r#"{"type":"tool_call","subtype":"completed","call_id":"c","name":"Read"}"#,
            "\n",
            r#"{"type":"result","result":"héllo"}"#,
        );
        let (text, tools, seen) = read(stdout, 3);
        assert_eq!(text, "héllo");
        assert_eq!(tools, 1);
        assert_eq!(seen.len(), 3);
        assert_eq!(seen[0], HarnessStreamEvent::TextDelta("héllo".to_owned()));
    }

    #[test]
    fn a_result_alone_and_a_plain_line_are_the_reply() {
        assert_eq!(read(r#"{"type":"result","result":"done"}"#, 64).0, "done");
        assert_eq!(read("not json\n", 64).0, "not json");
    }

    #[test]
    fn the_output_flag_is_normalised_as_before() {
        let kind = HarnessKind::parse("cursor").unwrap();
        let output = kind
            .one_shot()
            .and_then(|line| line.output.as_ref())
            .unwrap();
        let list = |args: &[&str]| args.iter().map(|a| (*a).to_owned()).collect::<Vec<_>>();
        let wanted = list(&["-p", "--output-format", "stream-json", "hello"]);
        for args in [
            &["-p", "--output-format", "text", "hello"][..],
            &["-p", "--output-format=text", "hello"],
            &["-p", "hello"],
        ] {
            assert_eq!(output.request(&list(args)), wanted);
        }
        assert!(output.requested(&list(&["--output-format=stream-json"])));
        assert!(!output.requested(&output.request(&list(&["--output-format", "json"]))));
    }
}
