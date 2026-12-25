use serde_json::Value;

/// Whether a request envelope's action changes stored state; the two lists only read.
pub fn request_writes(envelope: &Value) -> bool {
    use ferryx_hub::supervisor::request::Action;
    if envelope["action"] == "orchestration" {
        return envelope["payload"]["op"] != "view";
    }
    envelope["action"]
        .as_str()
        .and_then(Action::parse)
        .is_some_and(|action| !matches!(action, Action::LessonsList | Action::ReportRulesList))
}

/// Whether a lane-lifecycle operation changes stored rows when it answers 200.
pub fn lifecycle_writes(operation: &str) -> bool {
    matches!(
        operation,
        "apply" | "order" | "pin-tabs" | "identities" | "import"
    )
}
