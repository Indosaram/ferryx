//! Antigravity CLI (`agy`) native history reader (no upstream port; measured against agy 1.4.4).
//!
//! agy keeps two stores per conversation. The SQLite `conversations/<id>.db` `steps.step_payload`
//! column is protobuf with no published schema, so it is not read. The JSONL transcript the hooks
//! name as `transcriptPath`, `~/.gemini/antigravity-cli/brain/<id>/.system_generated/logs/
//! transcript_full.jsonl`, is (`.omo-parity/facts/local-2.md` §1 "Session store", item 2). Its
//! records are `{step_index, source, type, status, created_at, content?, thinking?, tool_calls?,
//! media?, error?}`; the role is in `type`:
//!
//! * `USER_INPUT` — the prompt, wrapped `<USER_REQUEST>\n…\n</USER_REQUEST>` and followed by
//!   `<ADDITIONAL_METADATA>` / `<USER_SETTINGS_CHANGE>` envelopes that are context, not prompt.
//! * `SYSTEM_MESSAGE` — a message the runtime put in the user's seat (`<SYSTEM_MESSAGE>…`).
//! * `PLANNER_RESPONSE` — the model: `thinking`, prose `content`, `tool_calls[{name, args}]`.
//! * `GENERIC` — a tool's output. Calls carry no id: the output of call `i` of the step at
//!   `step_index` S is the record at S+1+i, so this reader mints `agy-S-i` as the call id. It may
//!   carry `exit_code`, `status` (`DONE`, `ERROR` with `error`, `CANCELED`) and `media`.
//! * `ERROR_MESSAGE` — a runtime error (`error`), e.g. a 429 quota refusal.
//!
//! Pure: it reads the bytes the resolver handed over and never resolves a session itself.

use std::borrow::Cow;
use std::collections::HashMap;

use serde_json::Value;

use super::history_parse::{
    reference_bounded_tool_input, reference_field_u64, reference_tool_input,
    reference_tool_summary, reference_usage_counts, ReferenceTurnLog,
};
use super::transcript_image::ALLOWED_IMAGE_TYPES;
use super::types::{
    ReferenceHistoryParser, ReferenceImageRef, ReferenceNativeHistoryKind, ReferencePart,
    ReferenceSessionSelection, ReferenceTurn, ReferenceTurnSource,
};

const IMAGE_REF_PREFIX: &str = "agy:";
const EFFORTS: [&str; 4] = ["low", "medium", "high", "xhigh"];

/// The lane's parser: antigravity-transcript only; any other kind is refused.
pub fn parse_reference_antigravity_history(
    kind: ReferenceNativeHistoryKind,
    text: &str,
) -> Result<Vec<ReferenceTurn>, String> {
    if kind != ReferenceNativeHistoryKind::Antigravity {
        return Err(format!(
            "the antigravity history family reads antigravity-transcript only, not {}",
            kind.as_str()
        ));
    }
    Ok(parse_antigravity_transcript(text))
}

/// Compile-time proof that the lane satisfies the frozen signature.
const _: ReferenceHistoryParser = parse_reference_antigravity_history;

/// A page boundary: a prompt, or a message the runtime put in the user's seat.
pub fn antigravity_line_opens_turn(line: &str) -> bool {
    (line.contains("USER_INPUT") || line.contains("SYSTEM_MESSAGE"))
        && serde_json::from_str::<Value>(line).is_ok_and(|entry| {
            matches!(
                entry.get("type").and_then(Value::as_str),
                Some("USER_INPUT" | "SYSTEM_MESSAGE")
            )
        })
}

/// Split one agy transcript into turns. A torn or unparseable line is skipped.
pub fn parse_antigravity_transcript(text: &str) -> Vec<ReferenceTurn> {
    let mut log = ReferenceTurnLog::default();
    // The output step a call waits for, and its call id.
    let mut pending: HashMap<u64, String> = HashMap::new();
    let mut tool_images: HashMap<String, Vec<ReferenceImageRef>> = HashMap::new();
    for line in text.split('\n') {
        let Ok(entry) = serde_json::from_str::<Value>(line.trim()) else {
            continue;
        };
        let at = entry.get("created_at").and_then(Value::as_str);
        let content = entry.get("content").and_then(Value::as_str).unwrap_or("");
        match entry.get("type").and_then(Value::as_str) {
            Some("USER_INPUT") => {
                let prompt = user_request(content);
                let mut parts = Vec::new();
                if !prompt.is_empty() {
                    parts.push(ReferencePart::Text {
                        text: prompt,
                        phase: None,
                        id: None,
                    });
                }
                parts.extend(image_refs(&entry).into_iter().map(image_part));
                if parts.is_empty() {
                    continue;
                }
                log.user(at.map(str::to_string), None, parts);
            }
            Some("SYSTEM_MESSAGE") => {
                let message = system_message(content);
                if message.is_empty() {
                    continue;
                }
                log.user(
                    at.map(str::to_string),
                    Some(ReferenceTurnSource::Runtime),
                    vec![ReferencePart::Notice {
                        text: message,
                        source: Some("SYSTEM_MESSAGE".to_string()),
                        id: None,
                    }],
                );
            }
            Some("PLANNER_RESPONSE") => {
                if let Some(thinking) = entry
                    .get("thinking")
                    .and_then(Value::as_str)
                    .filter(|text| !text.is_empty())
                {
                    log.part(
                        at,
                        ReferencePart::Thinking {
                            text: thinking.to_string(),
                            id: None,
                        },
                    );
                }
                if !content.is_empty() {
                    log.part(
                        at,
                        ReferencePart::Text {
                            text: content.to_string(),
                            phase: None,
                            id: None,
                        },
                    );
                }
                let step = entry.get("step_index").and_then(Value::as_u64);
                let calls = entry.get("tool_calls").and_then(Value::as_array);
                for (index, call) in (0u64..).zip(calls.into_iter().flatten()) {
                    let Some(name) = call.get("name").and_then(Value::as_str) else {
                        continue;
                    };
                    let key = step.map_or_else(String::new, |step| {
                        let key = format!("agy-{step}-{index}");
                        pending.insert(step + 1 + index, key.clone());
                        key
                    });
                    let args = call.get("args");
                    let payload = args.cloned().unwrap_or(Value::Null);
                    log.tool(
                        at,
                        &key,
                        name,
                        reference_tool_summary(args),
                        reference_bounded_tool_input(name, &payload, reference_tool_input(args)),
                    );
                }
                log.annotate(
                    ReferenceNativeHistoryKind::Antigravity,
                    None,
                    reference_usage_counts(
                        reference_field_u64(&entry, "input_tokens"),
                        reference_field_u64(&entry, "output_tokens"),
                        reference_field_u64(&entry, "cache_read_tokens"),
                        reference_field_u64(&entry, "cache_write_tokens"),
                    ),
                );
            }
            Some("GENERIC") => {
                let images = image_refs(&entry);
                let step = entry.get("step_index").and_then(Value::as_u64);
                if let Some(key) = step.and_then(|step| pending.remove(&step)) {
                    let word = tool_status_word(&entry);
                    log.tool_output(at, &key, tool_output_text(&entry), word == "error");
                    log.tool_status(&key, word);
                    tool_images.insert(key, images);
                    continue;
                }
                if !content.is_empty() {
                    log.part(
                        at,
                        ReferencePart::Notice {
                            text: content.to_string(),
                            source: Some("GENERIC".to_string()),
                            id: None,
                        },
                    );
                }
                for image in images {
                    log.part(at, image_part(image));
                }
            }
            Some("ERROR_MESSAGE") => {
                if let Some(error) = entry
                    .get("error")
                    .and_then(Value::as_str)
                    .filter(|text| !text.is_empty())
                {
                    log.part(
                        at,
                        ReferencePart::Notice {
                            text: error.to_string(),
                            source: Some("ERROR_MESSAGE".to_string()),
                            id: None,
                        },
                    );
                }
            }
            _ => {}
        }
    }
    let mut turns = log.finish();
    for part in turns.iter_mut().flat_map(|turn| &mut turn.parts) {
        if let ReferencePart::Tool {
            call_id: Some(key),
            images,
            ..
        } = part
        {
            if let Some(found) = tool_images.remove(key) {
                *images = found;
            }
        }
    }
    turns
}

/// The whole output of every paired call, keyed by the call id the parser mints. The payload
/// route reads a cut output from here, since agy records no call id of their own.
pub fn antigravity_tool_outputs(bytes: &[u8]) -> Vec<(String, String)> {
    let mut pending: HashMap<u64, String> = HashMap::new();
    let mut outputs = Vec::new();
    for line in bytes.split(|byte| *byte == b'\n') {
        let Ok(entry) = serde_json::from_slice::<Value>(line) else {
            continue;
        };
        let Some(step) = entry.get("step_index").and_then(Value::as_u64) else {
            continue;
        };
        match entry.get("type").and_then(Value::as_str) {
            Some("PLANNER_RESPONSE") => {
                let calls = entry.get("tool_calls").and_then(Value::as_array);
                for (index, _) in (0u64..).zip(calls.into_iter().flatten()) {
                    pending.insert(step + 1 + index, format!("agy-{step}-{index}"));
                }
            }
            Some("GENERIC") => {
                if let Some(key) = pending.remove(&step) {
                    outputs.push((key, tool_output_text(&entry)));
                }
            }
            _ => {}
        }
    }
    outputs
}

/// The model the newest answer names, and the effort its id ends in.
pub fn antigravity_session_selection(text: &str) -> ReferenceSessionSelection {
    let model = text
        .lines()
        .rev()
        .filter(|line| line.contains("PLANNER_RESPONSE"))
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|entry| entry.get("type").and_then(Value::as_str) == Some("PLANNER_RESPONSE"))
        .find_map(|entry| {
            entry
                .get("model")
                .and_then(Value::as_str)
                .filter(|model| !model.is_empty())
                .map(str::to_string)
        });
    let effort = model
        .as_deref()
        .and_then(antigravity_model_effort)
        .map(str::to_string);
    ReferenceSessionSelection { model, effort }
}

/// The effort an agy model id ends in.
pub fn antigravity_model_effort(model: &str) -> Option<&str> {
    let (_, suffix) = model.rsplit_once('-')?;
    EFFORTS.contains(&suffix).then_some(suffix)
}

/// The step and media index an opaque `agy:<step>:<index>` image ref names.
pub(crate) fn parse_antigravity_image_ref(image_ref: &str) -> Option<(u64, usize)> {
    let (step, index) = image_ref.strip_prefix(IMAGE_REF_PREFIX)?.split_once(':')?;
    Some((step.parse().ok()?, index.parse().ok()?))
}

/// Refs for the record's media the image route serves. A ref names no path.
fn image_refs(entry: &Value) -> Vec<ReferenceImageRef> {
    let Some(step) = entry.get("step_index").and_then(Value::as_u64) else {
        return Vec::new();
    };
    let media = entry.get("media").and_then(Value::as_array);
    media
        .into_iter()
        .flatten()
        .enumerate()
        .filter_map(|(index, item)| {
            let media_type = item.get("mime_type").and_then(Value::as_str)?;
            ALLOWED_IMAGE_TYPES
                .contains(&media_type)
                .then(|| ReferenceImageRef {
                    media_type: media_type.to_string(),
                    r#ref: format!("{IMAGE_REF_PREFIX}{step}:{index}"),
                })
        })
        .collect()
}

fn image_part(image: ReferenceImageRef) -> ReferencePart {
    ReferencePart::Image {
        media_type: image.media_type,
        r#ref: image.r#ref,
        id: None,
    }
}

/// The lifecycle word of an output record. A word not measured as final (`RUNNING`) is left
/// empty, so the call claims no status.
fn tool_status_word(entry: &Value) -> &'static str {
    let failed_exit = entry
        .get("exit_code")
        .and_then(Value::as_i64)
        .is_some_and(|code| code != 0);
    match entry.get("status").and_then(Value::as_str) {
        Some("CANCELED") => "canceled",
        Some("ERROR" | "INVALID") => "error",
        _ if failed_exit => "error",
        Some("DONE") => "done",
        _ => "",
    }
}

/// An output record's text: its `error` when it has one, else the content without the leading
/// `Created At:` / `Completed At:` lines.
fn tool_output_text(entry: &Value) -> String {
    if let Some(error) = entry
        .get("error")
        .and_then(Value::as_str)
        .filter(|error| !error.is_empty())
    {
        return error.to_string();
    }
    let mut text = entry.get("content").and_then(Value::as_str).unwrap_or("");
    while text.starts_with("Created At:") || text.starts_with("Completed At:") {
        text = text.split_once('\n').map_or("", |(_, rest)| rest);
    }
    text.to_string()
}

/// The prompt inside agy's `<USER_REQUEST>` envelope; the metadata envelopes after it are not
/// the user's words. A record with no envelope is the prompt as written.
fn user_request(content: &str) -> String {
    match content.split_once("<USER_REQUEST>\n") {
        Some((_, rest)) => rest
            .split_once("\n</USER_REQUEST>")
            .map_or(rest, |(request, _)| request)
            .to_string(),
        None => content.trim().to_string(),
    }
}

/// The body of agy's `<SYSTEM_MESSAGE>` envelope (the last opening tag: the preamble names the tag
/// once in prose before the envelope opens), without the delivery header of each message in it.
fn system_message(content: &str) -> String {
    let body = match content.rsplit_once("<SYSTEM_MESSAGE>\n") {
        Some((_, rest)) => rest
            .split_once("\n</SYSTEM_MESSAGE>")
            .map_or(rest, |(body, _)| body),
        None => content.trim(),
    };
    body.lines()
        .map(|line| {
            line.strip_prefix("[Message] timestamp=")
                .and_then(|header| header.split_once(" content="))
                .map_or(Cow::Borrowed(line), |(_, text)| task_notice(text))
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Names a finished task as agy names a running one ("Background command is still running"),
/// without its internal id.
fn task_notice(text: &str) -> Cow<'_, str> {
    text.strip_prefix("Task id \"")
        .and_then(|rest| rest.split_once("\" "))
        .map_or(Cow::Borrowed(text), |(_, outcome)| {
            Cow::Owned(format!("Background command {outcome}"))
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{ReferenceToolStatus, ReferenceTurnRole};

    /// Redacted copies of real `brain/<id>/.system_generated/logs/transcript_full.jsonl` files.
    const TOOL_SESSION: &str = include_str!("fixtures/antigravity/history/tool-session.jsonl");
    const SUBAGENT_SESSION: &str =
        include_str!("fixtures/antigravity/history/subagent-session.jsonl");
    const QUOTA_ERROR: &str = include_str!("fixtures/antigravity/history/quota-error.jsonl");
    const PAIRED: &str = include_str!("fixtures/antigravity/history/paired-outputs.jsonl");

    fn parse(text: &str) -> Vec<ReferenceTurn> {
        parse_reference_antigravity_history(ReferenceNativeHistoryKind::Antigravity, text)
            .expect("antigravity reads its own store")
    }

    #[test]
    fn antigravity_session_pairs_each_output_with_its_call_in_order() {
        let turns = parse(TOOL_SESSION);
        assert_eq!(turns.len(), 2);
        assert_eq!(turns[0].role, ReferenceTurnRole::User);
        let ReferencePart::Text { text: prompt, .. } = &turns[0].parts[0] else {
            panic!("the prompt is text: {:?}", turns[0].parts);
        };
        assert!(
            prompt.starts_with("Use your generate_image tool"),
            "{prompt}"
        );
        assert!(!prompt.contains("ADDITIONAL_METADATA"), "{prompt}");
        let assistant = &turns[1];
        assert_eq!(assistant.role, ReferenceTurnRole::Assistant);
        assert_eq!(
            assistant.started_at.as_deref(),
            Some("2026-09-26T05:55:48Z")
        );
        assert_eq!(assistant.ended_at.as_deref(), Some("2026-09-26T05:56:19Z"));
        let tools: Vec<&str> = assistant
            .parts
            .iter()
            .filter_map(|part| match part {
                ReferencePart::Tool {
                    name,
                    output,
                    call_id,
                    status,
                    ..
                } => {
                    assert!(!output.starts_with("Created At:"), "{output}");
                    assert!(call_id.is_some(), "the reader mints a call id");
                    assert_eq!(*status, Some(ReferenceToolStatus::Completed));
                    Some(name.as_str())
                }
                _ => None,
            })
            .collect();
        assert_eq!(tools, ["generate_image", "run_command", "run_command"]);
        assert!(assistant.parts.iter().any(|part| matches!(
            part,
            ReferencePart::Tool { output, .. } if output.starts_with("Using prompt:")
        )));
        assert!(matches!(
            assistant.parts.first(),
            Some(ReferencePart::Thinking { .. })
        ));
        assert!(matches!(
            assistant.parts.last(),
            Some(ReferencePart::Text { text, .. }) if text.starts_with("SAVED ")
        ));
    }

    #[test]
    fn antigravity_runtime_messages_land_in_the_user_seat() {
        let turns = parse(SUBAGENT_SESSION);
        assert_eq!(turns[0].source, Some(ReferenceTurnSource::Runtime));
        let ReferencePart::Notice { text, source, .. } = &turns[0].parts[0] else {
            panic!("a system message is a notice: {:?}", turns[0].parts);
        };
        assert!(text.starts_with("Generate an image and save it"), "{text}");
        assert!(!text.contains("not actually sent by the user"), "{text}");
        assert_eq!(source.as_deref(), Some("SYSTEM_MESSAGE"));
        assert!(matches!(
            turns[1].parts.last(),
            Some(ReferencePart::Text { text, .. }) if text.starts_with("Icon generation complete.")
        ));
    }

    #[test]
    fn antigravity_task_notices_do_not_show_the_task_id() {
        let header = "[Message] timestamp=2026-12-30T02:38:11Z sender=c1/task-52 priority=MESSAGE_PRIORITY_HIGH content=";
        for (sent, shown) in [
            (
                "Task id \"c1/task-52\" finished with result:\nDuration: 24s",
                "Background command finished with result:\nDuration: 24s",
            ),
            (
                "Background command is still running after 480s: ls",
                "Background command is still running after 480s: ls",
            ),
        ] {
            assert_eq!(system_message(&format!("{header}{sent}")), shown);
        }
    }

    #[test]
    fn antigravity_runtime_errors_are_notices_on_the_answer() {
        let turns = parse(QUOTA_ERROR);
        assert_eq!(turns.len(), 2);
        assert_eq!(turns[1].parts.len(), 2);
        assert!(turns[1].parts.iter().all(|part| matches!(
            part,
            ReferencePart::Notice { text, source: Some(source), .. }
                if text.contains("RESOURCE_EXHAUSTED") && source == "ERROR_MESSAGE"
        )));
    }

    #[test]
    fn antigravity_turns_open_on_prompts_and_system_messages() {
        assert_eq!(
            TOOL_SESSION
                .lines()
                .filter(|line| antigravity_line_opens_turn(line))
                .count(),
            1
        );
        assert_eq!(
            SUBAGENT_SESSION
                .lines()
                .filter(|line| antigravity_line_opens_turn(line))
                .count(),
            1
        );
        assert!(!antigravity_line_opens_turn(
            r#"{"type":"PLANNER_RESPONSE","content":"USER_INPUT"}"#
        ));
    }

    #[test]
    fn antigravity_parser_refuses_another_family() {
        assert!(parse_reference_antigravity_history(
            ReferenceNativeHistoryKind::Copilot,
            TOOL_SESSION
        )
        .is_err());
        assert!(
            parse_reference_antigravity_history(ReferenceNativeHistoryKind::Unavailable, "")
                .is_err()
        );
    }

    #[test]
    fn native_work_antigravity_sums_recorded_tokens_and_ignores_prose() {
        let turns = parse(SUBAGENT_SESSION);
        let meta = turns[1]
            .meta
            .as_ref()
            .expect("planner records carry token fields");
        assert_eq!(
            meta.usage.as_ref().unwrap().input_tokens,
            Some(3337 + 6137 + 7312)
        );
        assert_eq!(
            meta.usage.as_ref().unwrap().output_tokens,
            Some(1561 + 1067 + 30)
        );
        assert_eq!(meta.usage.as_ref().unwrap().cache_read_tokens, Some(0));
        assert!(meta.usage.as_ref().unwrap().cache_write_tokens.is_none());
        let prose = r#"{"type":"PLANNER_RESPONSE","content":"usage input_tokens 9 status failed","created_at":"2026-10-14T14:00:00Z"}"#;
        let turns = parse(prose);
        assert!(turns[0].meta.is_none());
    }

    #[test]
    fn antigravity_outputs_join_their_calls_by_step_index() {
        let turns = parse(PAIRED);
        let tools: Vec<_> = turns
            .iter()
            .flat_map(|turn| &turn.parts)
            .filter_map(|part| match part {
                ReferencePart::Tool {
                    call_id,
                    output,
                    error,
                    status,
                    images,
                    ..
                } => Some((
                    call_id.as_deref()?,
                    output.as_str(),
                    *error,
                    *status,
                    images.len(),
                )),
                _ => None,
            })
            .collect();
        let done = Some(ReferenceToolStatus::Completed);
        let failed = Some(ReferenceToolStatus::Failed);
        let cancelled = Some(ReferenceToolStatus::Cancelled);
        assert_eq!(
            tools,
            [
                ("agy-1-0", "first output", None, done, 0),
                ("agy-1-1", "second output", Some(true), failed, 0),
                ("agy-4-0", "file not found", Some(true), failed, 0),
                ("agy-6-0", "stopped", None, cancelled, 0),
                ("agy-8-0", "screenshot taken", None, done, 1),
            ]
        );
        let notices: Vec<_> = turns
            .iter()
            .flat_map(|turn| &turn.parts)
            .filter(|part| matches!(part, ReferencePart::Notice { .. }))
            .collect();
        assert_eq!(notices.len(), 1, "the unpaired output stays a notice");
        assert!(matches!(
            &turns[0].parts[1],
            ReferencePart::Image { r#ref, .. } if r#ref == "agy:0:0"
        ));
        assert_eq!(
            antigravity_tool_outputs(PAIRED.as_bytes())[0],
            ("agy-1-1".to_string(), "second output".to_string())
        );
    }

    #[test]
    fn antigravity_output_whose_call_is_outside_the_page_stays_a_notice() {
        let page: String = PAIRED
            .lines()
            .skip(2)
            .map(|line| format!("{line}\n"))
            .collect();
        let turns = parse(&page);
        assert!(matches!(turns[0].parts[0], ReferencePart::Notice { .. }));
    }

    #[test]
    fn antigravity_selection_is_the_newest_answers_model() {
        assert_eq!(
            antigravity_session_selection(PAIRED),
            ReferenceSessionSelection {
                model: Some("gemini-helium-xhigh".to_string()),
                effort: Some("xhigh".to_string()),
            }
        );
        let plain = r#"{"type":"PLANNER_RESPONSE","model":"gemini-pro-orchestrator"}"#;
        assert_eq!(antigravity_session_selection(plain).effort, None);
        assert_eq!(antigravity_session_selection(""), Default::default());
    }
}
