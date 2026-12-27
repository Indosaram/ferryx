//! Owner text shared by every conversation surface: how a question reads and what may be learned.
use serde_json::Value;

/// A harness's question as the owner reads it in a chat.
pub fn question_text(prompt: &Value) -> String {
    let mut out = ["title", "message", "question"]
        .iter()
        .find_map(|key| prompt[*key].as_str())
        .unwrap_or("The agent has a question.")
        .to_owned();
    for option in prompt["options"].as_array().into_iter().flatten() {
        if let Some(label) = option
            .as_str()
            .or_else(|| option["label"].as_str())
            .or_else(|| option["name"].as_str())
        {
            out.push_str("\n- ");
            out.push_str(label);
        }
    }
    out
}

/// Line prefixes an owner uses to mark text as an exception for this one task. Such a line is
/// task context only: it is never sent to learning. Inbound parsing is language-tolerant: every
/// form is accepted whatever the owner's configured language.
pub const TASK_ONLY_PREFIXES: [&str; 6] = [
    "once:",
    "this time only:",
    "just this once:",
    "for this task only:",
    "이번만:",
    "이번 작업만:",
];

/// Splits owner text into what may be learned and its task-only lines. A line whose start
/// (case-insensitive, after whitespace) is one of [`TASK_ONLY_PREFIXES`] is task-only; the
/// prefix is removed from the task-only text.
pub fn split_task_only(text: &str) -> (String, Vec<String>) {
    let mut learnable = Vec::new();
    let mut once = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim_start();
        let lower = trimmed.to_lowercase();
        match TASK_ONLY_PREFIXES
            .iter()
            .find(|prefix| lower.starts_with(*prefix))
        {
            Some(prefix) => {
                // The prefixes are ASCII or whole Hangul syllables; lowercasing keeps byte
                // lengths of both, so the prefix length indexes the original line.
                let rest = trimmed.get(prefix.len()..).unwrap_or("").trim();
                if !rest.is_empty() {
                    once.push(rest.to_owned());
                }
            }
            None => learnable.push(line),
        }
    }
    (learnable.join("\n").trim().to_owned(), once)
}
