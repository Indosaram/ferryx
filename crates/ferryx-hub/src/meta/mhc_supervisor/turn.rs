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

impl TurnCollector {
    pub(super) fn observe(&mut self, event: &Value) -> Step {
        self.events += 1;
        if self.events > MAX_TURN_EVENTS {
            return Step::Refuse(SupervisorFault::protocol(
                "the turn exceeded the event limit",
            ));
        }
        match event.get("type").and_then(Value::as_str) {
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
                // No silent routing change: an answer from another provider or model than the
                // configured policy is discarded, whatever made the engine switch.
                if let (Some((provider, model)), Some(seen_provider), Some(seen_model)) =
                    (&self.expected, &self.provider, &self.model)
                {
                    if seen_provider != provider || seen_model != model {
                        return Step::Refuse(SupervisorFault::provider(&format!(
                            "the engine answered with {seen_provider}/{seen_model}, not the configured {provider}/{model}; the turn was discarded"
                        )));
                    }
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
                        self.text = text;
                        self.error = None;
                    }
                }
                Step::More
            }
            // The engine substituted a model: the plan forbids any fallback, so the answer is
            // discarded rather than attributed to the configured model.
            // Any model change outside the configured chain is a spend refusal, not a retry.
            Some("model_changed") => {
                let model = event
                    .get("model")
                    .and_then(|m| m.get("id").and_then(Value::as_str).or_else(|| m.as_str()))
                    .unwrap_or_default();
                if crate::spend_guard::refuse_model_switch(model).is_err() {
                    return Step::Refuse(SupervisorFault::provider(&format!(
                        "the engine fell back to {model} outside the configured fallback chain; the turn was discarded"
                    )));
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

/// The `provider/model` id of a role's route, as the availability breaker keys it.
pub(super) fn route_id(provider: &str, model: &str) -> String {
    if provider.trim().is_empty() {
        model.trim().to_owned()
    } else {
        format!("{}/{}", provider.trim(), model.trim())
    }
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
