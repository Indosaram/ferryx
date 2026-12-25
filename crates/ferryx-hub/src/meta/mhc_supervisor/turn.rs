use super::*;

pub(super) fn assistant_text(message: &Value) -> String {
    match message.get("content") {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Array(parts)) => parts
            .iter()
            .filter(|part| part.get("type").and_then(Value::as_str) == Some("text"))
            .filter_map(|part| part.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join(""),
        _ => String::new(),
    }
}

const TOOL_SUMMARY_MAX_CHARS: usize = 200;

fn clip_summary(text: &str) -> Option<String> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut clipped: String = trimmed.chars().take(TOOL_SUMMARY_MAX_CHARS).collect();
    if trimmed.chars().count() > TOOL_SUMMARY_MAX_CHARS {
        clipped.push_str("...");
    }
    Some(clipped)
}

fn tool_start_summary(event: &Value) -> Option<String> {
    if let Some(summary) = event.get("summary").and_then(Value::as_str) {
        if let Some(clipped) = clip_summary(summary) {
            return Some(clipped);
        }
    }
    let args = event.get("args")?.as_object()?;
    for key in [
        "command",
        "path",
        "file_path",
        "title",
        "query",
        "url",
        "goalId",
        "goal_id",
    ] {
        if let Some(value) = args.get(key).and_then(Value::as_str) {
            if let Some(clipped) = clip_summary(value) {
                return Some(clipped);
            }
        }
    }
    None
}

fn tool_end_ok(event: &Value) -> bool {
    if let Some(ok) = event.get("ok").and_then(Value::as_bool) {
        return ok;
    }
    if let Some(is_error) = event.get("isError").and_then(Value::as_bool) {
        return !is_error;
    }
    if let Some(error) = event.get("error") {
        if !error.is_null() && error != &Value::Bool(false) {
            return false;
        }
    }
    true
}

fn tool_end_summary(event: &Value, ok: bool) -> Option<String> {
    if let Some(summary) = event.get("summary").and_then(Value::as_str) {
        if let Some(clipped) = clip_summary(summary) {
            return Some(clipped);
        }
    }
    if !ok {
        if let Some(error) = event.get("error").and_then(Value::as_str) {
            if let Some(clipped) = clip_summary(error) {
                return Some(clipped);
            }
        }
    }
    None
}

fn tool_call_id(event: &Value) -> String {
    event
        .get("toolCallId")
        .or_else(|| event.get("callId"))
        .or_else(|| event.get("id"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

fn tool_call_name(event: &Value) -> String {
    event
        .get("toolName")
        .or_else(|| event.get("name"))
        .and_then(Value::as_str)
        .unwrap_or("tool")
        .to_owned()
}

fn extract_message_update_delta(event: &Value) -> Option<&str> {
    if let Some(ame) = event.get("assistantMessageEvent") {
        if ame.get("type").and_then(Value::as_str) == Some("text_delta") {
            return ame
                .get("delta")
                .or_else(|| ame.get("text"))
                .and_then(Value::as_str);
        }
        return None;
    }
    if let Some(delta) = event.get("delta") {
        if let Some(text) = delta.as_str() {
            return Some(text);
        }
        if delta.get("type").and_then(Value::as_str) == Some("text_delta") {
            return delta
                .get("text")
                .or_else(|| delta.get("delta"))
                .and_then(Value::as_str);
        }
        return None;
    }
    event.get("text").and_then(Value::as_str)
}

impl TurnCollector {
    fn emit(&self, event: MhcStreamEvent) {
        if let Some(callback) = &self.on_event {
            callback(event);
        }
    }

    fn push_delta(&mut self, delta: &str) -> Result<(), SupervisorFault> {
        if delta.is_empty() {
            return Ok(());
        }
        if self.message_streamed.len() + delta.len() > MAX_TURN_TEXT_BYTES {
            return Err(SupervisorFault::protocol(
                "the assistant text exceeds the size limit",
            ));
        }
        self.message_streamed.push_str(delta);
        if self.partial_text.len() + delta.len() <= MAX_TURN_TEXT_BYTES {
            self.partial_text.push_str(delta);
        }
        self.emit(MhcStreamEvent::TextDelta(delta.to_owned()));
        Ok(())
    }

    pub(super) fn observe(&mut self, event: &Value) -> Step {
        self.events += 1;
        if self.events > MAX_TURN_EVENTS {
            return Step::Refuse(SupervisorFault::protocol(
                "the turn exceeded the event limit",
            ));
        }
        match event.get("type").and_then(Value::as_str) {
            Some("message_start") => {
                if event
                    .get("message")
                    .and_then(|message| message.get("role"))
                    .and_then(Value::as_str)
                    == Some("assistant")
                {
                    self.message_streamed.clear();
                }
                Step::More
            }
            Some("message_update") => {
                if let Some(delta) = extract_message_update_delta(event) {
                    if let Err(fault) = self.push_delta(delta) {
                        return Step::Refuse(fault);
                    }
                } else if event.get("assistantMessageEvent").is_none()
                    && event.get("delta").is_none()
                {
                    if let Some(message) = event.get("message") {
                        if message.get("role").and_then(Value::as_str) == Some("assistant") {
                            let full = assistant_text(message);
                            if let Some(suffix) = full.strip_prefix(&self.message_streamed) {
                                let suffix = suffix.to_owned();
                                if let Err(fault) = self.push_delta(&suffix) {
                                    return Step::Refuse(fault);
                                }
                            }
                        }
                    }
                }
                Step::More
            }
            Some("text_delta" | "assistant_delta") => {
                if let Some(delta) = event
                    .get("delta")
                    .or_else(|| event.get("text"))
                    .or_else(|| event.get("content"))
                    .and_then(Value::as_str)
                {
                    if let Err(fault) = self.push_delta(delta) {
                        return Step::Refuse(fault);
                    }
                }
                Step::More
            }
            Some("tool_execution_start") => {
                self.emit(MhcStreamEvent::ToolStart {
                    call_id: tool_call_id(event),
                    name: tool_call_name(event),
                    summary: tool_start_summary(event),
                });
                Step::More
            }
            Some("tool_execution_end") => {
                let ok = tool_end_ok(event);
                self.emit(MhcStreamEvent::ToolEnd {
                    call_id: tool_call_id(event),
                    name: tool_call_name(event),
                    ok,
                    summary: tool_end_summary(event, ok),
                });
                Step::More
            }
            Some("message_end") => {
                let Some(message) = event.get("message") else {
                    return Step::More;
                };
                if message.get("role").and_then(Value::as_str) != Some("assistant") {
                    return Step::More;
                }
                if let Some(usage) = message.get("usage") {
                    self.usage.add_engine_usage(usage);
                }
                let text_of = |key: &str| {
                    message
                        .get(key)
                        .and_then(Value::as_str)
                        .filter(|value| !value.is_empty())
                        .map(str::to_owned)
                };
                if let Some(provider) = text_of("provider") {
                    self.provider = Some(provider);
                }
                if let Some(model) = text_of("model") {
                    self.model = Some(model);
                }
                if let Some(pinned) = &self.pinned {
                    let reported =
                        self.model
                            .as_deref()
                            .map(|model| match self.provider.as_deref() {
                                Some(provider) if !provider.is_empty() => {
                                    format!("{provider}/{model}")
                                }
                                _ => model.to_owned(),
                            });
                    if let Err(error) =
                        crate::spend_guard::check_model_pin(Some(pinned), reported.as_deref())
                    {
                        return Step::Refuse(SupervisorFault::provider(&error.to_string()));
                    }
                }
                match message.get("stopReason").and_then(Value::as_str) {
                    Some("error" | "aborted") => {
                        self.message_streamed.clear();
                        self.error = Some(
                            message
                                .get("errorMessage")
                                .and_then(Value::as_str)
                                .unwrap_or("the engine ended the turn with an error")
                                .to_owned(),
                        );
                    }
                    _ => {
                        let text = assistant_text(message);
                        if text.len() > MAX_TURN_TEXT_BYTES {
                            return Step::Refuse(SupervisorFault::protocol(
                                "the assistant text exceeds the size limit",
                            ));
                        }
                        if let Some(suffix) = text.strip_prefix(&self.message_streamed) {
                            if !suffix.is_empty() {
                                let suffix = suffix.to_owned();
                                if let Err(fault) = self.push_delta(&suffix) {
                                    return Step::Refuse(fault);
                                }
                            }
                        }
                        self.message_streamed.clear();
                        self.text = text;
                        self.error = None;
                    }
                }
                Step::More
            }
            Some("agent_settled") => Step::Settled(match self.error.take() {
                Some(error) => Err(SupervisorFault::from_turn_error(&error)),
                None => Ok(std::mem::take(&mut self.text)),
            }),
            Some("session_closed") => Step::Closed(
                event
                    .get("reason")
                    .and_then(Value::as_str)
                    .unwrap_or("unspecified")
                    .to_owned(),
            ),
            _ => Step::More,
        }
    }
}

/// True when a session record was emitted before the response that started a prompt (both
/// carry the reader's [`WORK_SEQUENCE_FIELD`] position). A record without a position is kept.
pub(super) fn before_start(event: &Value, accepted_at: u64) -> bool {
    event
        .get(WORK_SEQUENCE_FIELD)
        .and_then(Value::as_u64)
        .is_some_and(|position| position < accepted_at)
}

/// A dialog a supervisor session raised is cancelled: nobody answers it, and no decision may
/// wait on a person.
pub(super) fn ui_cancellation(event: &Value) -> Option<Value> {
    if event.get("type").and_then(Value::as_str) != Some("extension_ui_request") {
        return None;
    }
    let method = event.get("method").and_then(Value::as_str)?;
    if !DIALOG_METHODS.contains(&method) {
        return None;
    }
    let id = event.get("id")?;
    Some(json!({"type": "extension_ui_response", "id": id, "cancelled": true}))
}

/// Resolves when the cancel epoch moves past `epoch`; never when `enabled` is false.
pub(super) async fn cancel_signal(cancel: &mut watch::Receiver<u64>, epoch: u64, enabled: bool) {
    if !enabled {
        return std::future::pending().await;
    }
    loop {
        if *cancel.borrow_and_update() != epoch {
            return;
        }
        if cancel.changed().await.is_err() {
            return std::future::pending().await;
        }
    }
}

/// Resolves when the per-turn cancel handle is cancelled; never when `None`.
pub(super) async fn turn_cancel_signal(
    cancel: Option<&crate::supervisor_chat::cancel::TurnCancelHandle>,
) {
    match cancel {
        Some(handle) => handle.cancelled().await,
        None => std::future::pending().await,
    }
}

/// Resolves when the generation cancel receiver observes `true`; never when `None` or if the
/// sender is dropped without sending `true`.
pub(super) async fn generation_cancel_signal(cancel: &mut Option<watch::Receiver<bool>>) {
    let Some(rx) = cancel.as_mut() else {
        return std::future::pending().await;
    };
    loop {
        if *rx.borrow_and_update() {
            return;
        }
        if rx.changed().await.is_err() {
            return std::future::pending().await;
        }
    }
}

/// Resolves at `deadline`; never without one.
pub(super) async fn passed(deadline: Option<tokio::time::Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline).await,
        None => std::future::pending().await,
    }
}

impl TurnLink<'_> {
    /// Resolves with the fault that ends the turn from outside the engine. A passed deadline is
    /// a typed timeout, which counts against the role's health; only the hub's cancellation and
    /// a caller that went away are [`SupervisorFault::Cancelled`].
    pub(super) async fn interrupted(&mut self) -> SupervisorFault {
        tokio::select! {
            () = cancel_signal(self.cancel, self.epoch, self.cancellable) => SupervisorFault::Cancelled,
            () = self.caller.closed() => SupervisorFault::Cancelled,
            () = passed(self.deadline) => SupervisorFault::timeout("supervisor turn"),
        }
    }
}

pub(super) fn cleanup(
    engine: Arc<Engine>,
    handle: String,
    events: mpsc::UnboundedReceiver<Value>,
    abort: bool,
    close: bool,
    reset: bool,
) -> Option<Cleanup> {
    (abort || close || reset).then_some(Cleanup {
        engine,
        handle,
        events,
        abort,
        close,
        reset,
    })
}

/// mhc runs a prompt that starts with `/` as a slash command (`/model` would switch the
/// supervisor's model) instead of a turn; a leading space keeps such text an ordinary turn.
/// A prompt that trims to a bare `.` is mhc's manual-continue shortcut ("resume the most
/// recent intent") on any session with history. mhc trims before comparing, so a space does
/// not escape it; the dot is sent quoted instead.
pub(super) fn escape_command(message: &str) -> Cow<'_, str> {
    if message.trim() == "." {
        Cow::Borrowed("\".\"")
    } else if message.starts_with('/') {
        Cow::Owned(format!(" {message}"))
    } else {
        Cow::Borrowed(message)
    }
}

#[cfg(test)]
mod stream_tests {
    use super::*;

    fn collector_with_sink() -> (TurnCollector, Arc<Mutex<Vec<MhcStreamEvent>>>) {
        let events = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&events);
        let collector = TurnCollector {
            on_event: Some(Arc::new(move |ev| sink.lock().unwrap().push(ev))),
            ..TurnCollector::default()
        };
        (collector, events)
    }

    #[test]
    fn emits_incremental_deltas_and_avoids_duplicate_on_message_end() {
        let (mut collector, events) = collector_with_sink();
        assert!(matches!(
            collector.observe(&json!({
                "type": "message_update",
                "assistantMessageEvent": { "type": "text_delta", "delta": "Hel" }
            })),
            Step::More
        ));
        assert!(matches!(
            collector.observe(&json!({
                "type": "message_update",
                "assistantMessageEvent": { "type": "thinking_delta", "delta": "ignored" }
            })),
            Step::More
        ));
        assert!(matches!(
            collector.observe(&json!({ "type": "text_delta", "delta": "lo " })),
            Step::More
        ));
        assert!(matches!(
            collector.observe(&json!({ "type": "assistant_delta", "delta": "world" })),
            Step::More
        ));
        assert!(matches!(
            collector.observe(&json!({
                "type": "message_end",
                "message": {
                    "role": "assistant",
                    "content": [{ "type": "text", "text": "Hello world" }],
                    "stopReason": "stop"
                }
            })),
            Step::More
        ));
        let settled = collector.observe(&json!({ "type": "agent_settled" }));
        match settled {
            Step::Settled(Ok(text)) => assert_eq!(text, "Hello world"),
            _ => panic!("expected settled ok"),
        }
        assert_eq!(collector.partial_text, "Hello world");
        assert_eq!(
            *events.lock().unwrap(),
            vec![
                MhcStreamEvent::TextDelta("Hel".into()),
                MhcStreamEvent::TextDelta("lo ".into()),
                MhcStreamEvent::TextDelta("world".into()),
            ]
        );
    }

    #[test]
    fn emits_message_end_fallback_and_suffix_when_not_fully_streamed() {
        let (mut collector, events) = collector_with_sink();
        collector.observe(&json!({
            "type": "message_end",
            "message": {
                "role": "assistant",
                "content": [{ "type": "text", "text": "Full reply" }],
                "stopReason": "stop"
            }
        }));
        assert_eq!(collector.partial_text, "Full reply");
        assert_eq!(
            *events.lock().unwrap(),
            vec![MhcStreamEvent::TextDelta("Full reply".into())]
        );

        let (mut partial, partial_events) = collector_with_sink();
        partial.observe(&json!({ "type": "text_delta", "delta": "Hel" }));
        partial.observe(&json!({
            "type": "message_end",
            "message": {
                "role": "assistant",
                "content": [{ "type": "text", "text": "Hello!" }],
                "stopReason": "stop"
            }
        }));
        assert_eq!(partial.partial_text, "Hello!");
        assert_eq!(
            *partial_events.lock().unwrap(),
            vec![
                MhcStreamEvent::TextDelta("Hel".into()),
                MhcStreamEvent::TextDelta("lo!".into()),
            ]
        );
    }

    #[test]
    fn emits_tool_execution_start_and_end_and_retains_partial_text() {
        let (mut collector, events) = collector_with_sink();
        collector.observe(&json!({ "type": "text_delta", "delta": "Checking..." }));
        collector.observe(&json!({
            "type": "tool_execution_start",
            "toolCallId": "call-1",
            "toolName": "bash",
            "args": { "command": "cargo test" }
        }));
        collector.observe(&json!({
            "type": "tool_execution_end",
            "toolCallId": "call-1",
            "toolName": "bash",
            "isError": false
        }));
        collector.observe(&json!({
            "type": "tool_execution_end",
            "toolCallId": "call-2",
            "toolName": "read",
            "isError": true,
            "error": "missing file"
        }));
        assert_eq!(collector.partial_text, "Checking...");
        assert_eq!(
            *events.lock().unwrap(),
            vec![
                MhcStreamEvent::TextDelta("Checking...".into()),
                MhcStreamEvent::ToolStart {
                    call_id: "call-1".into(),
                    name: "bash".into(),
                    summary: Some("cargo test".into()),
                },
                MhcStreamEvent::ToolEnd {
                    call_id: "call-1".into(),
                    name: "bash".into(),
                    ok: true,
                    summary: None,
                },
                MhcStreamEvent::ToolEnd {
                    call_id: "call-2".into(),
                    name: "read".into(),
                    ok: false,
                    summary: Some("missing file".into()),
                },
            ]
        );
    }
}
